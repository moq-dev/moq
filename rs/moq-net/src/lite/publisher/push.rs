use super::*;

/// Writes one group's frames onto a Publish Group Stream, then where the group ends.
///
/// A push keeps no per-range state, so this is a FETCH reply's loop rather than [`GroupServe`]'s.
pub(crate) struct GroupWriter {
	writer: Writer<crate::transport::boxed::SendStream, Version>,
	group: group::Consumer,
	stamp: Option<Stamp>,
	clock: lite::Clock,
	frame: Option<frame::Consumer>,
	chunk: Option<crate::frame::Payload>,
	batch: Box<Objects>,
	batch_pos: usize,
	budget: kio::coop::Budget,
	step: Step,
	/// Whether a reset still delivers the header once it is written.
	reliable: bool,
}

enum Step {
	Frames,
	/// All is buffered, and the FIN follows it.
	Ending,
	/// The FIN is written, and the peer may not have all of it yet.
	Closing,
}

impl GroupWriter {
	/// Write `group` on `stream` as the publish `id` names on this hop.
	///
	/// The type goes first, as a link's transport expects of whoever opens a stream. `reliable` is
	/// the session's [`reliable_reset`](crate::transport::poll::Session::reliable_reset).
	pub fn new(
		stream: crate::transport::boxed::SendStream,
		id: u64,
		group: group::Consumer,
		timescale: Option<crate::Timescale>,
		reliable: bool,
	) -> Result<Self, Error> {
		let version = Version::Kixel;
		let frame_start = group.index();
		let mut writer = Writer::new(stream, version);
		let header = lite::Group {
			subscribe: id,
			key: group.start,
			frame_start,
		};
		let buffered = writer
			.buffer_varint(lite::push::GROUP)
			.and_then(|()| writer.buffer(&header));
		if let Err(err) = buffered {
			writer.abort(&err);
			return Err(err);
		}
		Ok(Self {
			clock: lite::Clock::new(version, group.start, frame_start),
			stamp: Stamp::new(version, timescale),
			writer,
			group,
			frame: None,
			chunk: None,
			batch: Box::default(),
			batch_pos: 0,
			budget: kio::coop::Budget::new(64),
			step: Step::Frames,
			reliable,
		})
	}

	pub fn set_priority(&mut self, priority: i64) {
		self.writer.set_priority(priority);
	}

	/// Whether the peer reads which group a stream that failed carries, though nothing more is sent:
	/// a reset here still delivers a [held](Writer::hold) header, but a peer that stopped the stream
	/// may have read none it did not acknowledge.
	pub fn accounts(&mut self) -> bool {
		let stopped = matches!(self.writer.poll_closed(&kio::Waiter::noop()), Poll::Ready(Err(_)));
		match stopped && !self.writer.preempted() {
			true => self.writer.held_acked(),
			false => self.writer.held(),
		}
	}

	/// Reset the stream, saying why.
	pub fn abort(self, err: &Error) {
		self.writer.abort(err);
	}

	/// Ready once the peer has the whole group, or with why it does not.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// A peer that wants no more of it frees the stream, though the group has nothing new to send.
		if matches!(self.step, Step::Frames)
			&& let Poll::Ready(closed) = self.writer.poll_closed(waiter)
		{
			return Poll::Ready(Err(closed.err().unwrap_or(Error::Stream(StreamError::Cancel))));
		}
		loop {
			ready!(self.budget.poll_yield(waiter));
			match self.step {
				Step::Frames => {}
				Step::Ending => {
					// A group that closed without an end leaves nothing for the FIN to ride on.
					let finished = match self.writer.is_flushed() {
						true => Poll::Ready(self.writer.finish()),
						false => self.writer.poll_flush_and_finish(waiter),
					};
					let Poll::Ready(finished) = finished else {
						return poll_given_up(&mut self.group, waiter)
							.map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
					};
					finished?;
					self.step = Step::Closing;
					continue;
				}
				Step::Closing => {
					let closed = self.writer.poll_closed(waiter);
					// Free stale bytes from the send window. A bare FIN holds none.
					let stale = closed.is_pending() && self.group.poll_expired(waiter) && !self.writer.acknowledged();
					return match stale {
						true => Poll::Ready(Err(Error::Stream(StreamError::Old))),
						false => closed,
					};
				}
			}
			// Flow control must not pin a stale group: its budget applies while it waits too.
			let Poll::Ready(flushed) = self.writer.poll_flush(waiter) else {
				return poll_given_up(&mut self.group, waiter).map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
			};
			flushed?;
			// The first flush is the header alone: nothing is buffered behind it before.
			if self.reliable && !self.writer.held() {
				self.writer.hold();
			}
			if let Some(pending) = &mut self.chunk {
				let Poll::Ready(written) = self.writer.poll_write(waiter, pending) else {
					return poll_given_up(&mut self.group, waiter).map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
				};
				written?;
				if !bytes::Buf::has_remaining(pending) {
					self.chunk = None;
				}
			} else if let Some(frame) = &mut self.frame {
				match ready!(frame.poll_read_chunk(waiter))? {
					Some(next) => self.chunk = Some(next.into()),
					None => self.frame = None,
				}
			} else if self.batch_pos < self.batch.len() {
				let batched = &mut self.batch[self.batch_pos];
				buffer_frame_info(
					&mut self.writer,
					Version::Kixel,
					batched.frame.timestamp,
					Body::new(false, batched.frame.payload.len() as u64, None),
					self.stamp,
					&mut self.clock,
				)?;
				let payload = std::mem::take(&mut batched.frame.payload);
				self.chunk = (!payload.is_empty()).then_some(payload);
				self.batch_pos += 1;
				self.group.keep_alive();
			} else if !ready!(self.poll_next(waiter))? {
				buffer_group_end(&mut self.writer, Version::Kixel, false, &self.group, &self.clock)?;
				self.step = Step::Ending;
			}
		}
	}

	/// Read on, or `false` at the group's end.
	fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool, Error>> {
		self.batch.clear();
		self.batch_pos = 0;
		match self.group.poll_read_objects(waiter, &mut self.batch) {
			Poll::Ready(Ok(count)) => return Poll::Ready(Ok(count > 0)),
			Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
			Poll::Pending if !self.group.saw_partial() => return Poll::Pending,
			Poll::Pending => {}
		}
		// A frame still arriving streams in chunks rather than waiting whole.
		let Some(next) = ready!(self.group.poll_next_frame(waiter))? else {
			return Poll::Ready(Ok(false));
		};
		buffer_frame_info(
			&mut self.writer,
			Version::Kixel,
			next.timestamp,
			Body::new(false, next.size, None),
			self.stamp,
			&mut self.clock,
		)?;
		self.frame = Some(next);
		Poll::Ready(Ok(true))
	}
}
