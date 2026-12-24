//! Outgoing streams and datagrams: their handles, scheduling, and errors.

use std::{io, task::Poll};

use bytes::Buf;
use thiserror::Error;
use tracing::trace;

use super::{
	Schedule, StreamsState,
	admission::{Admitted, Blocked, Rank},
	schedule::Slot,
};
use crate::connection::{ConnectionTag, send_buffer::SendBuffer, spaces::Retransmits, waits::Wait};
use crate::{Instant, StreamId, VarInt, frame};

#[derive(Debug)]
pub(super) struct Send {
	pub(super) max_data: u64,
	pub(super) state: SendState,
	pub(super) pending: SendBuffer,
	pub(super) priority: i64,
	pub(super) slot: Slot,
	/// Value of `max_data` for which a `STREAM_DATA_BLOCKED` frame was most recently queued
	///
	/// A new frame is only queued once the peer has raised the limit.
	pub(super) data_blocked_limit: Option<u64>,
	/// Who stopped the stream's writer, if anyone, which its writes and finish then fail with
	pub(super) stopped: Option<Stop>,
	/// The lowest offset a [`Stream::poll_acked`] call is waiting for
	pub(super) notify: Option<u64>,
	/// The application gave up the stream's ID with [`Stream::release`], so its end is not kept
	pub(super) released: bool,
	/// Whether its writer waits for connection credit
	pub(super) blocked: Blocked,
	/// The acknowledged prefix past what `pending` still tracks: what was acknowledged before a
	/// reset truncated it, extended by data sent before the reset and acknowledged after
	pub(super) truncated_acked: u64,
	/// The transmitted prefix past what `pending` still tracks: what went out before a reset
	/// truncated it
	pub(super) truncated_sent: u64,
	/// When the stream is given up, until it is reset. Boxed so a stream without one, as every
	/// stream starts, holds only a pointer.
	pub(super) deadline: Option<Box<Deadline>>,
}

impl Send {
	pub(super) fn new(max_data: VarInt) -> Box<Self> {
		Box::new(Self {
			max_data: max_data.into(),
			state: SendState::Ready,
			pending: SendBuffer::new(),
			priority: 0,
			slot: Slot::default(),
			data_blocked_limit: None,
			stopped: None,
			notify: None,
			released: false,
			truncated_acked: 0,
			truncated_sent: 0,
			blocked: Blocked::No,
			deadline: None,
		})
	}

	/// The order its writer is admitted in among the connection's writers.
	pub(super) fn rank(&self, schedule: &Schedule<StreamId, frame::OutgoingDatagram>) -> Rank {
		Rank::new(schedule.slot_group(&self.slot), self.priority)
	}

	/// Whether the stream has been reset
	pub(super) fn is_reset(&self) -> bool {
		matches!(self.state, SendState::ResetSent { .. })
	}

	/// Whether the peer sent STOP_SENDING, so it reads none of what is still owed
	pub(super) fn peer_stopped(&self) -> bool {
		matches!(self.stopped, Some(Stop::Peer(_)))
	}

	pub(super) fn finish(&mut self) -> Result<(), Error> {
		if let Some(stop) = self.stopped {
			Err(Error::Stopped(stop.code()))
		} else if self.state == SendState::Ready {
			self.pending.finish();
			self.state = SendState::DataSent {
				finish_acked: false,
				fin_pending: true,
			};
			Ok(())
		} else {
			Err(Error::Closed)
		}
	}

	/// Queue as much of `data` as `limit` and the stream's flow control allow, or `None` when
	/// either has no room.
	///
	/// All but small chunks are taken with [`Buf::copy_to_bytes`], which a
	/// [`Bytes`](bytes::Bytes) source splits off without copying.
	pub(super) fn write(&mut self, data: &mut impl Buf, limit: u64) -> Result<Option<usize>, Error> {
		// A stop wins over the finish or reset it interrupted, as in `end`
		if let Some(stop) = self.stopped {
			return Err(Error::Stopped(stop.code()));
		}
		if !self.is_writable() {
			return Err(Error::Closed);
		}
		// Nothing to queue, so neither flow control nor an empty STREAM frame is involved
		if !data.has_remaining() {
			return Ok(Some(0));
		}
		let budget = self.max_data - self.pending.offset();
		if budget == 0 || limit == 0 {
			return Ok(None);
		}
		let limit = usize::try_from(limit.min(budget)).unwrap_or(usize::MAX);
		Ok(Some(self.pending.write(data, limit)))
	}

	/// How the stream ended, if it has: a peer's stop, or a quiesce's, wins over the end it
	/// interrupted.
	pub(super) fn end(&self) -> Option<End> {
		if let Some(stop) = self.stopped {
			return Some(End::Stopped(stop.code()));
		}
		match self.state {
			SendState::ResetSent { error_code, .. } => Some(End::Reset(error_code)),
			SendState::DataSent { finish_acked: true, .. } if self.pending.is_fully_acked() => Some(End::Finished),
			_ => None,
		}
	}

	/// Update stream state due to a reset sent by the local application
	///
	/// Data below `reliable_size` is still delivered; everything after it is abandoned. Returns
	/// the Reliable Size of the reset to send now, or `None` while a reset that may not go ahead
	/// of its data (`!ahead`) still has data below `reliable_size` to acknowledge, after which
	/// [`take_held_reset`](Self::take_held_reset) releases it.
	pub(super) fn reset(&mut self, error_code: VarInt, reliable_size: u64, ahead: bool) -> Option<u64> {
		use SendState::*;
		let (DataSent { .. } | Ready) = self.state else {
			return None;
		};
		debug_assert!(reliable_size <= self.pending.offset());
		let final_size = self.pending.offset();
		self.truncate(reliable_size);
		let held = match self.stopped {
			// A quiesce sends its streams' resets together, once everything written to them arrived.
			Some(Stop::Quiesce(_)) => Held::UntilQuiesced,
			_ if ahead || self.pending.is_fully_acked() => Held::Sent,
			_ => Held::UntilAcked,
		};
		self.state = ResetSent {
			final_size,
			reliable_size,
			error_code,
			held,
			acked: None,
		};
		(held == Held::Sent).then_some(reliable_size)
	}

	/// Release a held RESET_STREAM_AT once the ordered transport takes its prefix, returning
	/// its Reliable Size
	pub(super) fn take_held_reset(&mut self) -> Option<u64> {
		let SendState::ResetSent {
			held, reliable_size, ..
		} = &mut self.state
		else {
			return None;
		};
		if *held != Held::UntilAcked || !self.pending.is_fully_acked() {
			return None;
		}
		*held = Held::Sent;
		Some(*reliable_size)
	}

	/// Release a reset held while the stream was quiesced, returning its Reliable Size
	pub(super) fn take_quiesced_reset(&mut self) -> Option<u64> {
		let SendState::ResetSent {
			held, reliable_size, ..
		} = &mut self.state
		else {
			return None;
		};
		if *held != Held::UntilQuiesced {
			return None;
		}
		*held = Held::Sent;
		Some(*reliable_size)
	}

	/// The Reliable Size this stream's reset delivers, if it was reset
	pub(super) fn reliable_size(&self) -> Option<u64> {
		match self.state {
			SendState::ResetSent { reliable_size, .. } => Some(reliable_size),
			_ => None,
		}
	}

	/// Abandon the data a reset still delivers, returning the Reliable Size of 0 for the reset to
	/// send now
	///
	/// For a peer that sent STOP_SENDING, which will not read it. This releases a held
	/// RESET_STREAM, and replaces a RESET_STREAM_AT whose data is still unacknowledged.
	pub(super) fn abandon_reliable(&mut self) -> Option<u64> {
		let SendState::ResetSent {
			reliable_size, held, ..
		} = &mut self.state
		else {
			return None;
		};
		if self.pending.is_fully_acked() {
			return None;
		}
		*reliable_size = 0;
		*held = Held::Sent;
		self.truncate(0);
		Some(0)
	}

	/// The frame announcing this stream's reset, if it was reset
	///
	/// It carries a Reliable Size only when the peer accepts RESET_STREAM_AT (`at`).
	pub(super) fn reset_frame(&self, id: StreamId, at: bool) -> Option<frame::ResetStream> {
		let SendState::ResetSent {
			final_size,
			reliable_size,
			error_code,
			..
		} = self.state
		else {
			return None;
		};
		Some(frame::ResetStream {
			id,
			error_code,
			final_offset: VarInt::try_from(final_size).expect("impossibly large offset"),
			// A zero Reliable Size is a plain RESET_STREAM, which any peer accepts
			reliable_size: (at && reliable_size > 0)
				.then(|| VarInt::try_from(reliable_size).expect("impossibly large offset")),
		})
	}

	/// Handle acknowledgement of a reset frame sent while the Reliable Size was `reliable_size`
	///
	/// Returns whether the current reset and all data below its Reliable Size have been
	/// acknowledged
	pub(super) fn reset_acked(&mut self, reliable_size: u64) -> bool {
		let SendState::ResetSent { acked, .. } = &mut self.state else {
			return false;
		};
		// Sizes only shrink, so the smallest one acknowledged is the latest
		*acked = Some(acked.map_or(reliable_size, |acked| acked.min(reliable_size)));
		self.is_reset_acked() && self.pending.is_fully_acked()
	}

	/// Whether the peer acknowledged a reset carrying the current Reliable Size, rather than one
	/// that STOP_SENDING has since shrunk
	fn is_reset_acked(&self) -> bool {
		matches!(
			self.state,
			SendState::ResetSent { reliable_size, acked, .. } if acked == Some(reliable_size)
		)
	}

	/// Whether data reaching the peer at `arrival` makes the stream's deadline, if it has one
	pub(super) fn arrives(&self, arrival: Instant) -> bool {
		self.deadline.as_ref().is_none_or(|deadline| deadline.at >= arrival)
	}

	/// Handle STOP_SENDING
	///
	/// Returns true if the stream was stopped due to this frame, and false if the peer, or the
	/// stream's deadline, had stopped it before. The peer's stop replaces a quiesce's: the peer
	/// reads nothing more.
	pub(super) fn try_stop(&mut self, error_code: VarInt) -> bool {
		if matches!(self.stopped, Some(Stop::Peer(_) | Stop::Deadline(_))) {
			return false;
		}
		self.stopped = Some(Stop::Peer(error_code));
		true
	}

	/// Returns whether the stream has been finished or reset, and all data it still owes the peer
	/// has been acknowledged
	pub(super) fn ack(&mut self, frame: frame::StreamMeta) -> bool {
		self.pending.ack(frame.offsets.clone());
		// `pending` ignores data a reset truncated, but data sent before the reset was still
		// delivered. Only a range continuing the prefix extends it, so a reordered one is lost.
		let acked = self.acked_len();
		if frame.offsets.start <= acked && frame.offsets.end > acked {
			self.truncated_acked = frame.offsets.end;
		}
		match &mut self.state {
			SendState::DataSent { finish_acked, .. } => {
				*finish_acked |= frame.fin;
				*finish_acked && self.pending.is_fully_acked()
			}
			SendState::ResetSent { .. } => self.is_reset_acked() && self.pending.is_fully_acked(),
			SendState::Ready => false,
		}
	}

	/// Whether the peer acknowledged everything before `offset`, noting to report it if not
	pub(super) fn acked(&mut self, offset: u64) -> Result<bool, Error> {
		// An acknowledgment no longer means the peer reads the data
		if let Some(Stop::Peer(code)) = self.stopped {
			return Err(Error::Stopped(code));
		}
		// Includes data acknowledged before a reset truncated it
		if offset <= self.acked_len() {
			return Ok(true);
		}
		// A reset dropped the rest
		if offset > self.pending.offset() {
			return Err(self.stopped.map_or(Error::Closed, |stop| Error::Stopped(stop.code())));
		}
		self.notify = Some(self.notify.map_or(offset, |notify| notify.min(offset)));
		Ok(false)
	}

	/// Whether the acknowledged prefix reached the lowest offset a waiter is waiting for, which
	/// then wakes every waiter on the stream
	pub(super) fn take_acked(&mut self) -> bool {
		if self.notify.is_none_or(|notify| self.pending.acked() < notify) {
			return false;
		}
		self.notify = None;
		true
	}

	/// Whether a waiter is waiting on the acknowledged prefix, which a reset or STOP_SENDING may
	/// fail, so every waiter on the stream wakes
	pub(super) fn take_waiting(&mut self) -> bool {
		self.notify.take().is_some()
	}

	/// Handle increase to stream-level flow control limit
	///
	/// Returns whether the stream was unblocked
	pub(super) fn increase_max_data(&mut self, offset: u64) -> bool {
		if offset <= self.max_data || self.state != SendState::Ready {
			return false;
		}
		let was_blocked = self.pending.offset() == self.max_data;
		self.max_data = offset;
		was_blocked
	}

	pub(super) fn offset(&self) -> u64 {
		self.pending.offset()
	}

	/// The end of the acknowledged prefix, including what a reset discarded after it
	pub(super) fn acked_len(&self) -> u64 {
		self.pending.acked().max(self.truncated_acked)
	}

	/// The end of the prefix transmitted at least once, including what a reset discarded after it
	pub(super) fn sent_len(&self) -> u64 {
		self.pending.sent().max(self.truncated_sent)
	}

	/// Drop the data from `end` on, remembering the acknowledged and transmitted prefixes
	fn truncate(&mut self, end: u64) {
		self.truncated_acked = self.acked_len();
		self.truncated_sent = self.sent_len();
		self.pending.truncate(end);
	}

	pub(super) fn is_pending(&self) -> bool {
		self.pending.has_unsent_data() || matches!(self.state, SendState::DataSent { fin_pending: true, .. })
	}

	pub(super) fn is_writable(&self) -> bool {
		matches!(self.state, SendState::Ready)
	}
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(super) enum SendState {
	/// Sending new data
	Ready,
	/// Stream was finished; now sending retransmits only
	DataSent {
		finish_acked: bool,
		/// A frame with the FIN bit is due, even without new data
		fin_pending: bool,
	},
	/// Reset by the application, while data below `reliable_size` is still delivered
	///
	/// QMux holds RESET_STREAM_AT until its ordered transport takes the prefix.
	ResetSent {
		final_size: u64,
		reliable_size: u64,
		error_code: VarInt,
		held: Held,
		/// The smallest Reliable Size an acknowledged reset frame carried
		acked: Option<u64>,
	},
}

/// Whether a reset frame waits to be sent
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(super) enum Held {
	/// It went out
	Sent,
	/// Until the ordered transport takes the data below the Reliable Size
	UntilAcked,
	/// Until the quiesce that stopped the stream sends every reset together
	UntilQuiesced,
}

/// Who stopped a stream's writer, with the code it sees the stream stopped with
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(super) enum Stop {
	/// The peer sent STOP_SENDING, so it reads none of what a reset would still deliver
	Peer(VarInt),
	/// A quiesce, so the peer still reads what was written
	Quiesce(VarInt),
	/// Its deadline, which reset it
	Deadline(VarInt),
}

impl Stop {
	/// The code the writer sees the stream stopped with
	pub(super) fn code(self) -> VarInt {
		match self {
			Self::Peer(code) | Self::Quiesce(code) | Self::Deadline(code) => code,
		}
	}
}

/// An outgoing stream, from [`Connection::send_stream`](crate::connection::Connection::send_stream)
///
/// A borrowed view by ID: the stream lives on in the connection after this is dropped, and
/// calls on an ID the stream no longer has state for fail with [`Error::Closed`].
pub struct Stream<'a> {
	pub(crate) id: StreamId,
	pub(crate) state: &'a mut StreamsState,
	pub(crate) pending: &'a mut Retransmits,
	/// The connection ended, so nothing more is written
	pub(crate) closed: bool,
}

impl<'a> Stream<'a> {
	/// Drive a bare `StreamsState` without a connection, for the `streams` fuzz target
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn new(id: StreamId, state: &'a mut StreamsState, pending: &'a mut Retransmits, closed: bool) -> Self {
		Self {
			id,
			state,
			pending,
			closed,
		}
	}

	/// Queue as much of `data` as the stream and connection accept now, returning how many bytes
	///
	/// All but small chunks are taken with [`Buf::copy_to_bytes`], which a [`Bytes`](bytes::Bytes)
	/// source splits off without copying. Pending registers `waiter` until flow control or the send
	/// buffer has room, the peer stops the stream, or it is finished, reset, or released. Fails with
	/// [`Error::Stopped`] and the code from then until [`Self::release`] once the stream was stopped,
	/// even if it was since reset, and with [`Error::ConnectionLost`] once the connection is lost.
	///
	/// Use `&kio::Waiter::noop()` to poll without waiting. A blocked poll can still queue
	/// DATA_BLOCKED or STREAM_DATA_BLOCKED for the peer.
	pub fn poll_write(&mut self, waiter: &kio::Waiter, data: &mut impl Buf) -> Poll<Result<usize, Error>> {
		if let Some(written) = self.write_now(data, waiter)? {
			return Poll::Ready(Ok(written));
		}
		if self.state.waits.lost().is_some() {
			return Poll::Ready(Err(Error::ConnectionLost));
		}
		self.state.waits.register(self.id, Wait::Write, waiter);
		Poll::Pending
	}

	/// [`Self::poll_write`] without waiting, for tests and the fuzz target.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn try_write(&mut self, data: &mut impl Buf) -> Poll<Result<usize, Error>> {
		self.poll_write(&kio::Waiter::noop(), data)
	}

	/// [`Self::try_write`] when something must fit, for tests.
	///
	/// # Panics
	/// - when nothing fits
	#[cfg(test)]
	pub(crate) fn write(&mut self, data: &mut impl Buf) -> Result<usize, Error> {
		match self.try_write(data) {
			Poll::Ready(result) => result,
			Poll::Pending => panic!("write blocked"),
		}
	}

	/// The bytes of `data` queued, or `None` when nothing fits, waiting in line for credit when
	/// something can wake the writer: `waiter`, or an earlier poll's.
	fn write_now(&mut self, data: &mut impl Buf, waiter: &kio::Waiter) -> Result<Option<usize>, Error> {
		debug_assert!(!self.state.credit_freed, "an ACK batch was left open");
		if self.closed {
			// A stop still wins over the connection's end, as it does for `finish`
			if let Ok(Some(code)) = self.stopped() {
				return Err(Error::Stopped(code));
			}
			trace!(%self.id, "write blocked; connection draining");
			return Ok(None);
		}

		let room = self.state.write_limit();
		let admitted = match self.state.admission.is_idle() {
			// No writer is blocked or holds a grant, and no headroom could reach this write: no
			// stream is grouped, or there is room to spare. The usual case.
			true if !self.state.pending.any_grouped()
				|| room >= (data.remaining() as u64).saturating_add(Rank::max_headroom(self.state.headroom_base())) =>
			{
				Admitted {
					own: 0,
					limit: room,
					prior_turn: None,
				}
			}
			_ => self.state.admit(self.id, room, data.remaining() as u64),
		};
		let Admitted { own, limit, prior_turn } = admitted;
		let max_data = self.state.max_send_data(self.id);
		let Ok(stream) = StreamsState::send_mut(&mut self.state.send, self.id, max_data) else {
			// A grant it held passes on
			if own > 0 {
				self.state.pass_credit();
			}
			return Err(self.gone());
		};
		let was_pending = stream.is_pending();
		let written = match stream.write(data, limit) {
			Ok(written) => written,
			Err(e) => {
				// The poll ended its grant, which a stream that cannot write passes on
				if own > 0 {
					self.state.pass_credit();
				}
				return Err(e);
			}
		};
		let Some(written) = written else {
			// Report both limits before sleeping. Either can rise without waking the writer
			// while the other still blocks it.
			if stream.offset() == stream.max_data && stream.data_blocked_limit != Some(stream.max_data) {
				stream.data_blocked_limit = Some(stream.max_data);
				self.pending.stream_data_blocked.insert(self.id);
				self.state.waits.wake_transmit();
			}
			if limit == 0 {
				trace!(
					stream = %self.id, max_data = self.state.max_data, data_sent = self.state.data_sent,
					"write blocked by connection-level flow control or send window"
				);
				if waiter.is_noop() && prior_turn.is_none() {
					self.state.admission.polled(&mut stream.blocked);
				} else {
					let rank = stream.rank(&self.state.pending);
					let demand = data.remaining() as u64;
					self.state
						.admission
						.wait(self.id, &mut stream.blocked, rank, demand, prior_turn);
					// A late waiter can be the first to need an otherwise idle grant's timer.
					if prior_turn.is_none() && self.state.admission.granted() > 0 {
						self.state.waits.wake_timer();
					}
				}
				// Only report the peer's limit, not our own send window.
				if self.state.data_sent == self.state.max_data {
					// A new episode wakes a transmit to date it, even with no new DATA_BLOCKED.
					let mut wake = self.state.send_stalled();
					if self.state.data_blocked_limit != Some(self.state.max_data) {
						self.state.data_blocked_limit = Some(self.state.max_data);
						self.pending.data_blocked = true;
						wake = true;
					}
					if wake {
						self.state.waits.wake_transmit();
					}
				}
			}
			return Ok(None);
		};
		if written == 0 {
			return Ok(Some(0));
		}
		self.state.data_sent += written as u64;
		self.state.buffered_data += written as u64;
		trace!(stream = %self.id, "wrote {} bytes", written);
		if !was_pending {
			self.state.pending.push(self.id, &mut stream.slot, stream.priority);
			if let Some(deadline) = &stream.deadline {
				self.state.pending.expect(deadline.at, self.id);
			}
		}
		self.state.waits.wake_transmit();
		Ok(Some(written))
	}

	/// Why a write or finish on a stream without state fails: the stop that ended it, which is
	/// kept until [`Self::release`], or [`Error::Closed`]
	fn gone(&self) -> Error {
		match self.state.ends.get(&self.id) {
			Some(&(End::Stopped(code), ..)) => Error::Stopped(code),
			_ => Error::Closed,
		}
	}

	/// The code of the peer's STOP_SENDING, or `None` while it sent none
	///
	/// Kept until [`Self::release`], so it can be asked after the stream's state is gone.
	pub fn stopped(&self) -> Result<Option<VarInt>, Error> {
		Ok(match self.end()? {
			Some(End::Stopped(code)) => Some(code),
			_ => None,
		})
	}

	/// Wait for the stream to end, resolving to the peer's stop code, or `None` once the peer
	/// acknowledged every byte of a finish, or the stream was reset
	///
	/// Pending registers `waiter` until then, or until the stream is released. Fails with
	/// [`Error::ConnectionLost`] once the connection is lost first.
	pub fn poll_stopped(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<VarInt>, Error>> {
		self.poll_end(waiter).map_ok(|end| match end {
			End::Stopped(code) => Some(code),
			End::Finished | End::Reset(_) => None,
		})
	}

	/// Wait for the stream to end, as [`Self::end`] reports it
	pub(crate) fn poll_end(&mut self, waiter: &kio::Waiter) -> Poll<Result<End, Error>> {
		match self.end()? {
			Some(end) => Poll::Ready(Ok(end)),
			None if self.state.waits.lost().is_some() => Poll::Ready(Err(Error::ConnectionLost)),
			None => {
				self.state.waits.register(self.id, Wait::End, waiter);
				Poll::Pending
			}
		}
	}

	/// How the stream ended, or `None` while it is still going
	///
	/// The peer's stop, a reset, or a finish every byte of which the peer acknowledged. Kept
	/// until [`Self::release`], so it can be asked after the stream's state is gone.
	pub(crate) fn end(&self) -> Result<Option<End>, Error> {
		match self.state.send.get(&self.id) {
			Some(Some(stream)) if stream.released => Err(Error::Closed),
			Some(Some(stream)) => Ok(stream.end()),
			Some(None) => Ok(None),
			None => self
				.state
				.ends
				.get(&self.id)
				.map(|&(end, ..)| Some(end))
				.ok_or(Error::Closed),
		}
	}

	/// Give up the stream's ID: how it ended, as [`Self::stopped`] reports it, is no longer kept
	///
	/// The stream itself carries on, so finish or reset it first. Every later call on the ID
	/// fails with [`Error::Closed`]. Without it, the end of every finished or reset stream is
	/// kept for the connection's life.
	pub fn release(self) {
		if self.state.ends.remove(&self.id).is_some() {
			if self.state.ends.capacity() > self.state.ends.len().saturating_mul(4) {
				self.state.ends.shrink_to_fit();
			}
			return;
		}
		let max_data = self.state.max_send_data(self.id);
		if let Ok(stream) = StreamsState::send_mut(&mut self.state.send, self.id, max_data) {
			stream.released = true;
			// Every wait on the ID now fails with Closed.
			for wait in [Wait::Write, Wait::End, Wait::Acked] {
				self.state.waits.wake(self.id, wait);
			}
		}
	}

	/// Finish the stream, signalling that no more data will be sent
	///
	/// Fails with [`Error::Stopped`] and the code once the stream was stopped, as
	/// [`Self::poll_write`] does, or with [`Error::Closed`] once it was finished, reset, or
	/// released. If this fails, the peer never
	/// acknowledges a finish.
	pub fn finish(&mut self) -> Result<(), Error> {
		let max_data = self.state.max_send_data(self.id);
		let Ok(stream) = StreamsState::send_mut(&mut self.state.send, self.id, max_data) else {
			return Err(self.gone());
		};
		let was_pending = stream.is_pending();
		stream.finish()?;
		self.pending.drop_stream_data_blocked(self.id);
		if !was_pending {
			self.state.pending.push(self.id, &mut stream.slot, stream.priority);
		}
		if self.state.admission.remove(self.id, &mut stream.blocked) {
			self.state.pass_credit();
		}
		// A writer waiting on it learns it is closed.
		self.state.waits.wake(self.id, Wait::Write);
		self.state.waits.wake_transmit();

		Ok(())
	}

	/// Abandon transmitting data on the stream
	///
	/// Fails with [`Error::Closed`] if the stream was already reset or is gone.
	pub fn reset(&mut self, error_code: VarInt) -> Result<(), Error> {
		self.reset_to(0, error_code, false)
	}

	/// The offset the next write starts at, which is how many bytes were written so far
	///
	/// After a reset, the bytes the reset still delivers. Zero before the first write, or once
	/// the stream is gone.
	pub fn offset(&self) -> Offset {
		let value = match self.state.send.get(&self.id) {
			Some(Some(stream)) => stream.offset(),
			_ => 0,
		};
		Offset {
			id: self.id,
			tag: self.state.tag,
			value,
		}
	}

	/// How many leading bytes of the stream the peer acknowledged, each counted once
	///
	/// Like [`Self::poll_acked`], an acknowledgment only means the peer's QUIC stack holds the data.
	/// After a reset, the prefix acknowledged before the stream was freed. Zero once the stream
	/// is gone.
	pub fn acked_len(&self) -> u64 {
		match self.state.send.get(&self.id) {
			Some(Some(stream)) => stream.acked_len(),
			Some(None) => 0,
			None => self.state.ends.get(&self.id).map_or(0, |&(_, acked, _)| acked),
		}
	}

	/// How many leading bytes of the stream went out at least once, retransmits counted once
	///
	/// Bytes written but still queued are not part of it, and a reset keeps what went out before
	/// it. After a reset, the prefix transmitted before the stream was freed. Zero once the stream
	/// is gone.
	pub fn sent_len(&self) -> u64 {
		match self.state.send.get(&self.id) {
			Some(Some(stream)) => stream.sent_len(),
			Some(None) => 0,
			None => self.state.ends.get(&self.id).map_or(0, |&(.., sent)| sent),
		}
	}

	/// Observe delivery across a reset, independent of [`Self::poll_acked`] and [`Self::release`].
	///
	/// Reports how many bytes below `offset` are unsent and how many remain outside the
	/// acknowledged prefix, initially and as ACKs cover data already sent. Runs inline,
	/// so the observer must not block or reenter the connection. Observation ends when
	/// those bytes arrive, the stream settles or the connection closes. Only the initial
	/// report is guaranteed if already observing or the connection's send window is
	/// already committed to other observations.
	///
	/// # Panics
	/// If `offset` came from another stream.
	pub fn observe_acks(&mut self, offset: Offset, mut report: Box<dyn FnMut(u64, u64) + std::marker::Send + Sync>) {
		let offset = self.own(offset);
		let sent = self.sent_len().min(offset);
		let acked = self.acked_len().min(offset);
		report(offset - sent, offset - acked);
		if acked < sent
			&& !self.closed
			&& let Some(Some(stream)) = self.state.send.get(&self.id)
		{
			self.state.observations.get_or_insert_default().register(
				self.id,
				stream,
				offset,
				self.state.send_window,
				report,
			);
		}
	}

	/// Whether the peer acknowledged every byte before `offset`, as [`Self::poll_acked`] answers
	/// it without waiting
	pub(crate) fn acked(&mut self, offset: Offset) -> Result<bool, Error> {
		let offset = self.own(offset);
		let acked = match self.state.send.get_mut(&self.id) {
			Some(Some(stream)) if !stream.released => stream.acked(offset),
			// Nothing was written, so an offset of it is 0.
			Some(None) => Ok(true),
			Some(Some(_)) => Err(Error::Closed),
			// A reset keeps answering for the prefix the peer acknowledged before it freed the stream.
			None => match self.state.ends.get(&self.id) {
				Some((End::Finished, ..)) => Ok(true),
				Some((End::Reset(_), acked, _)) if offset <= *acked => Ok(true),
				_ => Err(self.gone()),
			},
		};
		match acked {
			// A stream already stopped keeps reporting its stop, as writes do.
			Ok(false) if self.closed => Err(match self.stopped() {
				Ok(Some(code)) => Error::Stopped(code),
				_ => Error::Closed,
			}),
			acked => acked,
		}
	}

	/// Wait for the peer to acknowledge every byte before `offset`
	///
	/// An acknowledgment only means the peer's QUIC stack holds the data, not that its
	/// application read it. Pending registers `waiter` until the answer changes. The stream holds
	/// only its lowest waiting offset, so every waiter on it polls again then.
	///
	/// Fails with the code of the peer's STOP_SENDING as [`Error::Stopped`] once it no longer
	/// reads the stream, even for bytes it acknowledged, and with [`Error::Closed`] once it will
	/// never acknowledge them: a reset dropped the data before `offset`, or the stream was
	/// released. Fails with [`Error::ConnectionLost`] instead once the connection is lost. A
	/// stream stopped by a quiesce keeps answering for what the peer acknowledged while its state
	/// lives, and otherwise fails with the quiesce's code as [`Error::Stopped`], as writes do.
	///
	/// # Panics
	/// - when `offset` came from another stream
	pub fn poll_acked(&mut self, waiter: &kio::Waiter, offset: Offset) -> Poll<Result<(), Error>> {
		match self.acked(offset) {
			Ok(true) => Poll::Ready(Ok(())),
			Ok(false) => {
				self.state.waits.register(self.id, Wait::Acked, waiter);
				Poll::Pending
			}
			Err(Error::Closed) if self.state.waits.lost().is_some() => Poll::Ready(Err(Error::ConnectionLost)),
			Err(err) => Poll::Ready(Err(err)),
		}
	}

	/// Abandon the stream, keeping the prefix before `offset` only with RESET_STREAM_AT.
	///
	/// A peer that accepts RESET_STREAM_AT reads the prefix before the error. QMux sends
	/// the prefix ahead of the reset. Without the extension, or after STOP_SENDING, this
	/// sends a plain RESET_STREAM immediately and discards all buffered data.
	///
	/// Fails with [`Error::Closed`] if the stream was already reset or is gone.
	///
	/// # Panics
	/// - when `offset` came from another stream
	pub fn reset_at(&mut self, offset: Offset, error_code: VarInt) -> Result<(), Error> {
		let offset = self.own(offset);
		self.reset_to(offset, error_code, false)
	}

	/// The value of an offset minted for this stream.
	fn own(&self, offset: Offset) -> u64 {
		assert!(
			offset.id == self.id && offset.tag == self.state.tag,
			"offset used on another stream"
		);
		offset.value
	}

	/// Set when the stream is given up, or with `None` never, which is how it starts
	///
	/// From then on nothing is sent, or sent again once lost, that can't reach the peer by
	/// [`Deadline::at`]: the stream is reset instead, giving up its buffered data and the send
	/// window it holds at once. Writes, [`Self::poll_stopped`], and [`Self::poll_acked`] past what
	/// arrived then report [`Error::Stopped`] with [`Deadline::code`], as if the peer had stopped
	/// it. Data in flight at the deadline may still arrive, so only its loss gives the stream up.
	///
	/// Data sent now is taken to arrive half the path's minimum round trip later, so a path whose
	/// queue delays it further delivers some bytes late but gives up none that were on time. A
	/// stream a quiesce stopped is never given up.
	///
	/// Fails with [`Error::Closed`] once the stream was reset or is gone.
	///
	/// # Panics
	/// - when [`Deadline::offset`] came from another stream
	pub fn set_deadline(&mut self, deadline: Option<Deadline>) -> Result<(), Error> {
		if let Some(offset) = deadline.and_then(|deadline| deadline.offset) {
			self.own(offset);
		}
		let max_data = self.state.max_send_data(self.id);
		let stream = StreamsState::send_mut(&mut self.state.send, self.id, max_data)?;
		if stream.is_reset() {
			return Err(Error::Closed);
		}
		if let Some(prior) = &stream.deadline {
			self.state.pending.forget(prior.at, self.id);
		}
		if let Some(deadline) = &deadline
			&& stream.is_pending()
		{
			self.state.pending.expect(deadline.at, self.id);
			// It may already be late
			self.state.waits.wake_transmit();
		}
		stream.deadline = deadline.map(Box::new);
		Ok(())
	}

	/// Give the stream up at its deadline if it still has data to send, returning whether it did
	///
	/// Nothing is late about a bare FIN, which tells a peer holding every byte so.
	pub(super) fn expire(&mut self) -> bool {
		let Some(Some(stream)) = self.state.send.get_mut(&self.id) else {
			return false;
		};
		if !stream.pending.has_unsent_data() || matches!(stream.stopped, Some(Stop::Quiesce(_))) {
			return false;
		}
		let Some(deadline) = stream.deadline.as_deref().copied() else {
			return false;
		};
		self.reset_to(deadline.offset.map_or(0, u64::from), deadline.code, true)
			.is_ok()
	}

	/// Reset the stream, keeping what was written before `offset` reliable: its writer, or if
	/// `expired` its deadline, which outlives [`Self::release`]
	fn reset_to(&mut self, offset: u64, error_code: VarInt, expired: bool) -> Result<(), Error> {
		let ahead = self.state.reset_ahead();
		let stream = match expired {
			true => self.state.send.get_mut(&self.id).and_then(Option::as_deref_mut),
			false => {
				let max_data = self.state.max_send_data(self.id);
				Some(StreamsState::send_mut(&mut self.state.send, self.id, max_data)?)
			}
		};
		// None or a redundant reset
		let Some(stream) = stream.filter(|stream| !stream.is_reset()) else {
			return Err(Error::Closed);
		};
		if expired {
			// The writer sees why, unless the peer stopped it first
			stream.stopped.get_or_insert(Stop::Deadline(error_code));
		}
		if let Some(deadline) = stream.deadline.take() {
			self.state.pending.forget(deadline.at, self.id);
		}
		// An offset is minted from what was written, which only grows until a reset.
		debug_assert!(offset <= stream.offset(), "reset past the data written");
		let reliable_size = match stream.stopped {
			// The peer that sent STOP_SENDING will not read the prefix
			Some(Stop::Peer(_)) => 0,
			// A quiesce stopped the writer so what it wrote reaches the peer, whatever the
			// writer's own reset asks.
			Some(Stop::Quiesce(_)) => stream.offset(),
			// A plain RESET_STREAM lets the peer discard even acknowledged bytes.
			Some(Stop::Deadline(_)) | None if self.state.peer_reset_stream_at => offset,
			Some(Stop::Deadline(_)) | None => 0,
		};

		// Restore the portion of the send window consumed by the data that we aren't about to
		// send. We leave flow control alone because the peer's responsible for issuing additional
		// credit based on the final offset communicated in the RESET_STREAM frame we send.
		let buffered = stream.pending.buffered();
		let send = stream.reset(error_code, reliable_size, ahead);
		self.pending.drop_stream_data_blocked(self.id);
		self.state.admission.remove(self.id, &mut stream.blocked);
		self.state.buffered_data -= buffered - stream.pending.buffered();
		// The reset may drop the last of what the peer had yet to acknowledge, which a quiesce
		// waits for, as a peer's earlier STOP_SENDING has it.
		let drained = stream.pending.is_fully_acked();
		let waiting = stream.take_waiting();
		// Only data below the Reliable Size is left to send
		if !stream.is_pending() {
			self.state.pending.remove(&mut stream.slot);
		}
		if let Some(reliable_size) = send {
			self.pending.reset_stream.insert(self.id, reliable_size);
			self.state.waits.wake_transmit();
		}
		if waiting {
			self.state.waits.wake(self.id, Wait::Acked);
		}
		if drained {
			self.state.waits.wake_ended();
		}
		// The stream ended, and a writer waiting on it learns it is closed.
		self.state.waits.wake(self.id, Wait::End);
		self.state.waits.wake(self.id, Wait::Write);
		self.state.pass_credit();

		Ok(())
	}

	/// Set the priority within the stream's send group, or session-wide when ungrouped
	///
	/// Higher values go first; equal values share bytes round robin. A queued stream moves at
	/// once, behind the streams already queued at its new priority.
	pub fn set_priority(&mut self, priority: i64) -> Result<(), Error> {
		let max_data = self.state.max_send_data(self.id);
		let stream = StreamsState::send_mut(&mut self.state.send, self.id, max_data)?;
		stream.priority = priority;
		self.state.pending.set_stream_priority(&mut stream.slot, priority);
		if stream.blocked == Blocked::Waiting {
			self.state.rerank(self.id);
		}
		Ok(())
	}

	/// The priority of the stream
	pub fn priority(&self) -> Result<i64, Error> {
		match self.state.send.get(&self.id) {
			Some(Some(stream)) if stream.released => Err(Error::Closed),
			Some(stream) => Ok(stream.as_ref().map(|s| s.priority).unwrap_or_default()),
			None => Err(Error::Closed),
		}
	}

	/// Move the stream into a send group, or with `None` back to the ungrouped streams
	///
	/// Ungrouped streams are sent before any send group. A queued stream keeps its place.
	///
	/// # Panics
	/// - when `group` was opened on another connection
	pub fn set_group(&mut self, group: Option<&Group>) -> Result<(), Error> {
		let group = group.map(|g| g.index(self.state.tag));
		let max_data = self.state.max_send_data(self.id);
		let stream = StreamsState::send_mut(&mut self.state.send, self.id, max_data)?;
		self.state
			.pending
			.join(self.id, &mut stream.slot, group, stream.priority);
		if stream.blocked == Blocked::Waiting {
			self.state.rerank(self.id);
		}
		// The group levels changed, which can lower others' headroom
		self.state.pass_credit();
		Ok(())
	}
}

/// A position in an outgoing stream, from [`Stream::offset`]
///
/// Only the stream it came from takes it, so it never points past the data written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Offset {
	id: StreamId,
	tag: ConnectionTag,
	value: u64,
}

impl Offset {
	/// The same stream's offset `value` bytes in, at or before this one, for tests and the fuzz
	/// target.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn rewind(self, value: u64) -> Self {
		assert!(value <= self.value, "rewound past {}", self.value);
		Self { value, ..self }
	}
}

impl From<Offset> for u64 {
	fn from(offset: Offset) -> Self {
		offset.value
	}
}

/// When an outgoing stream is given up, and the reset that does so; see [`Stream::set_deadline`]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Deadline {
	/// When data stops being worth anything to the peer: what would arrive later is not sent
	pub at: Instant,
	/// The code of the reset, which the stream's writer also sees it stopped with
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
}

/// How an outgoing stream ended
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
	/// Finished, and the peer acknowledged every byte
	Finished,
	/// The peer asked us to stop sending, with its code, or the stream's deadline reset it
	Stopped(VarInt),
	/// Reset by us, with our code
	Reset(VarInt),
}

/// Scheduling of outgoing streams between send groups
///
/// A higher priority group preempts every lower one, and groups of equal priority get an
/// equal share of bytes no matter how many streams each has queued. Streams outside any group
/// go before all of it. A group's datagrams, from [`Datagrams::send`](crate::connection::Datagrams::send),
/// share its bytes in the same order.
pub struct Groups<'a> {
	pub(crate) state: &'a mut StreamsState,
}

impl Groups<'_> {
	/// Open a send group at `priority`
	pub fn open(&mut self, priority: i64) -> Group {
		Group {
			index: self.state.pending.open_group(priority),
			tag: self.state.tag,
		}
	}

	/// Release a send group; its streams keep their place until they finish
	///
	/// # Panics
	/// - when `group` was opened on another connection
	pub fn close(&mut self, group: Group) {
		let index = group.index(self.state.tag);
		self.state.pending.close_group(index);
	}

	/// Change a group's priority, moving any data it has queued along with it
	///
	/// # Panics
	/// - when `group` was opened on another connection
	pub fn set_priority(&mut self, group: &Group, priority: i64) {
		let index = group.index(self.state.tag);
		self.state.set_group_priority(index, priority);
	}

	/// The group's priority
	///
	/// # Panics
	/// - when `group` was opened on another connection
	pub fn priority(&self, group: &Group) -> i64 {
		self.state.pending.group_priority(group.index(self.state.tag))
	}
}

/// How an outgoing stream or datagram is scheduled, like W3C WebTransport's send options
///
/// The default is ungrouped at priority 0.
#[derive(Debug, Default, Clone, Copy)]
pub struct Options<'a> {
	/// The send group to join, or `None` for the ungrouped streams that go before every group
	pub group: Option<&'a Group>,
	/// The priority within the group: higher goes first, and a datagram goes ahead of a
	/// stream of equal priority
	pub priority: i64,
}

/// A send group, from [`Groups::open`]
///
/// Release it with [`Groups::close`] on the connection that opened it.
#[derive(Debug, PartialEq, Eq)]
#[must_use = "a send group lives until it is closed"]
pub struct Group {
	index: usize,
	tag: ConnectionTag,
}

impl Group {
	pub(crate) fn index(&self, tag: ConnectionTag) -> usize {
		assert_eq!(self.tag, tag, "send group used on another connection");
		self.index
	}
}

/// Why a stream write failed
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
	/// The stream was stopped with this code: by the peer's STOP_SENDING, by a quiesce, or by its
	/// [`Deadline`]
	#[error("stopped: {0}")]
	Stopped(VarInt),
	/// The stream was finished, reset, or released, or was never opened
	#[error("closed stream")]
	Closed,
	/// The connection was lost; [`Connection::poll_closed`](crate::connection::Connection::poll_closed)
	/// says why
	#[error("connection lost")]
	ConnectionLost,
}

impl From<Error> for io::Error {
	fn from(err: Error) -> Self {
		let kind = match err {
			Error::Stopped(_) => io::ErrorKind::ConnectionReset,
			Error::Closed | Error::ConnectionLost => io::ErrorKind::NotConnected,
		};
		Self::new(kind, err)
	}
}
