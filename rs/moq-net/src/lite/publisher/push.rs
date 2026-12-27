use super::*;
use crate::coding::Flushing;

/// Writes one group's frames onto a Publish Group Stream, then where the group ends.
///
/// A push keeps no per-range state, so this is a FETCH reply's loop rather than [`GroupServe`]'s.
pub(crate) struct GroupWriter {
	step: Step,
	group: group::Consumer,
	stamp: Option<Stamp>,
	clock: lite::Clock,
	frame: Option<frame::Consumer>,
	chunk: Option<crate::frame::Payload>,
	batch: Box<Objects>,
	batch_pos: usize,
	budget: kio::coop::Budget,
	/// Whether a reset still delivers the header once it is written.
	reliable: bool,
}

enum Step {
	Frames(Writer<crate::transport::boxed::SendStream, Version>),
	/// All is buffered, and the FIN follows it.
	Ending(Flushing<crate::transport::boxed::SendStream, Version>),
	/// The FIN is written, and the peer may not have all of it yet.
	Closing(CancelUnacked<crate::transport::boxed::SendStream, Version>),
	/// The peer has all of it, or the stream failed and leaves this for [`GroupWriter::accounts`].
	Done {
		accounts: bool,
	},
}

impl Step {
	fn writer(&mut self) -> &mut Writer<crate::transport::boxed::SendStream, Version> {
		match self {
			Self::Frames(writer) => writer,
			_ => unreachable!("written to only while frames remain"),
		}
	}
}

/// [`GroupWriter::accounts`] for a stream that `failed` on the transport, or that this side gives up.
fn accounted(failed: bool, fate: StreamFate) -> bool {
	match failed && !fate.preempted {
		true => fate.held_acked,
		false => fate.held,
	}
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
			step: Step::Frames(writer),
			group,
			frame: None,
			chunk: None,
			batch: Box::default(),
			batch_pos: 0,
			budget: kio::coop::Budget::new(64),
			reliable,
		})
	}

	pub fn set_priority(&mut self, priority: i64) {
		match &mut self.step {
			Step::Frames(writer) => writer.set_priority(priority),
			Step::Ending(flushing) => flushing.set_priority(priority),
			Step::Closing(closing) => closing.set_priority(priority),
			Step::Done { .. } => {}
		}
	}

	/// Whether the peer reads which group a stream that failed carries, though nothing more is sent:
	/// a reset here still delivers a [held](Writer::hold) header, but a peer that stopped the stream
	/// may have read none it did not acknowledge.
	pub fn accounts(&mut self) -> bool {
		let (failed, fate) = match &mut self.step {
			Step::Frames(writer) => writer.ending(),
			Step::Ending(flushing) => flushing.ending(),
			// Polled first: the peer may have stopped it since, which delivers nothing more.
			Step::Closing(closing) => {
				let accounts = match closing.poll_tracked(&kio::Waiter::noop()) {
					Poll::Ready(Ok(())) => true,
					Poll::Ready(Err((_, fate))) => accounted(true, fate),
					// One the peer has whole is never reset.
					Poll::Pending => return closing.acknowledged() || closing.fate().held,
				};
				self.step = Step::Done { accounts };
				return accounts;
			}
			Step::Done { accounts } => return *accounts,
		};
		accounted(failed.is_some(), fate)
	}

	/// Reset the stream, saying why, unless the peer has the whole group already.
	pub fn abort(self, err: &Error) {
		match self.step {
			Step::Frames(writer) => writer.abort(err),
			Step::Ending(flushing) => flushing.abort(err),
			Step::Closing(closing) => closing.abort(err),
			Step::Done { .. } => {}
		}
	}

	/// The stream failed, and is gone.
	fn failed(&mut self, (err, fate): (Error, StreamFate)) -> Poll<Result<(), Error>> {
		self.step = Step::Done {
			accounts: accounted(true, fate),
		};
		Poll::Ready(Err(err))
	}

	/// Ready once the peer has the whole group, or with why it does not.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		// A peer that wants no more of it frees the stream, though the group has nothing new to send.
		if let Step::Frames(writer) = &mut self.step
			&& let Poll::Ready(closed) = writer.poll_closed(waiter)
		{
			return Poll::Ready(Err(closed.err().unwrap_or(Error::Stream(StreamError::Cancel))));
		}
		loop {
			ready!(self.budget.poll_yield(waiter));
			let writer = match &mut self.step {
				Step::Frames(writer) => writer,
				Step::Ending(flushing) => {
					let Poll::Ready(finished) = flushing.poll_tracked(waiter) else {
						return poll_given_up(&mut self.group, waiter)
							.map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
					};
					match finished {
						Ok(closing) => self.step = Step::Closing(CancelUnacked::new(closing)),
						Err(failed) => return self.failed(failed),
					}
					continue;
				}
				Step::Closing(closing) => {
					return match closing.poll_tracked(waiter) {
						Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
						Poll::Ready(Err(failed)) => self.failed(failed),
						// Free stale bytes from the send window. A bare FIN holds none.
						Poll::Pending if self.group.poll_expired(waiter) && !closing.acknowledged() => {
							Poll::Ready(Err(Error::Stream(StreamError::Old)))
						}
						Poll::Pending => Poll::Pending,
					};
				}
				Step::Done { .. } => return Poll::Ready(Ok(())),
			};
			// Flow control must not pin a stale group: its budget applies while it waits too.
			let Poll::Ready(flushed) = writer.poll_flush(waiter) else {
				return poll_given_up(&mut self.group, waiter).map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
			};
			flushed?;
			// The first flush is the header alone: nothing is buffered behind it before.
			if self.reliable && !writer.held() {
				writer.hold();
			}
			if let Some(pending) = &mut self.chunk {
				let Poll::Ready(written) = writer.poll_write(waiter, pending) else {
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
					writer,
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
				buffer_group_end(self.step.writer(), Version::Kixel, false, &self.group, &self.clock)?;
				let done = Step::Done { accounts: false };
				if let Step::Frames(writer) = std::mem::replace(&mut self.step, done) {
					self.step = Step::Ending(writer.flushing());
				}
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
			self.step.writer(),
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
