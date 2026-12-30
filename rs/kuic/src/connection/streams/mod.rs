use std::{mem, task::Poll};

use tracing::trace;

use super::spaces::{Retransmits, ThinRetransmits};
use crate::{Dir, StreamId, connection::Error, frame};

mod lease;
pub mod recv;
use recv::{Asked, Reader, Recv};

mod admission;
#[cfg(test)]
mod saturated;
mod schedule;
#[cfg(test)]
mod slots;
use schedule::{Next, Schedule};

pub mod send;
use send::{Send, SendState};

mod state;
pub(crate) use state::StreamsState;

/// Access to streams
pub struct Streams<'a> {
	pub(super) state: &'a mut StreamsState,
	pub(super) pending: &'a mut Retransmits,
	/// The connection ended, so no stream opens
	pub(super) closed: bool,
}

impl<'a> Streams<'a> {
	/// Drive a bare `StreamsState` without a connection, for the `streams` fuzz target
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn new(state: &'a mut StreamsState, pending: &'a mut Retransmits, closed: bool) -> Self {
		Self { state, pending, closed }
	}

	/// Open a stream if the peer's limit and our own allow, as [`Self::poll_open`] does without waiting
	pub(crate) fn open(&mut self, dir: Dir, options: send::Options<'_>) -> Option<StreamId> {
		let group = options.group.map(|g| g.index(self.state.tag));
		if self.closed {
			return None;
		}

		if self.state.next[dir as usize] >= self.state.max[dir as usize] {
			// One STREAMS_BLOCKED per limit: each refusal past the first would cost a packet of
			// its own, saying what the peer already heard
			if !mem::replace(&mut self.state.open_refused[dir as usize], true) {
				self.state.streams_blocked[dir as usize] = true;
				self.state.waits.wake_transmit();
			}
			return None;
		}
		// Our own limit, which the peer cannot raise, so it hears no STREAMS_BLOCKED
		if self.state.local_full(dir) {
			return None;
		}

		self.state.next[dir as usize] += 1;
		self.state.local_open[dir as usize] += 1;
		let id = StreamId::new(self.state.side, dir, self.state.next[dir as usize] - 1);
		self.state.insert_local(id);
		self.state.send_streams += 1;

		// Send state is allocated on first use, so the default schedule needs none.
		if group.is_some() || options.priority != 0 {
			let max_send_data = self.state.max_send_data(id);
			let stream = self.state.send.get_mut(&id).unwrap().insert(Send::new(max_send_data));
			stream.priority = options.priority;
			self.state.pending.join(id, &mut stream.slot, group, stream.priority);
		}
		// Opening still succeeds, so the application learns the stream ended as a peer's stop
		// would tell it.
		if let Some(&code) = self.state.quiesce.as_deref() {
			self.state.open_quiesced(id, code, self.pending);
		}
		Some(id)
	}

	/// Accept a stream the peer opened, as [`Self::poll_accept`] does without waiting
	pub(crate) fn accept(&mut self, dir: Dir) -> Option<StreamId> {
		if self.state.next_remote[dir as usize] == self.state.next_reported_remote[dir as usize] {
			return None;
		}

		let x = self.state.next_reported_remote[dir as usize];
		self.state.next_reported_remote[dir as usize] = x + 1;
		self.state.materialize(StreamId::new(!self.state.side, dir, x));
		if dir == Dir::Bi {
			self.state.send_streams += 1;
		}
		// A quiesce waiting on the stream can end it now.
		self.state.waits.wake_ended();

		Some(StreamId::new(!self.state.side, dir, x))
	}

	/// Open a stream, its sending half scheduled by `options`, or wait for room for another
	///
	/// Room takes both the peer's stream limit in `dir` and our own
	/// [`max_local_streams`](crate::Limits::max_local_streams), or
	/// [`max_streams`](crate::Limits::max_streams) where unset. Ours counts each stream opened
	/// here until the peer acknowledged the end of what we send and ended what it sends. Pending
	/// registers `waiter` until either limit makes room. Fails once the connection is lost. Use `&kio::Waiter::noop()` to poll without waiting.
	///
	/// # Panics
	/// - when `options.group` was opened on another connection
	pub fn poll_open(
		&mut self,
		waiter: &kio::Waiter,
		dir: Dir,
		options: send::Options<'_>,
	) -> Poll<Result<StreamId, Error>> {
		if let Some(err) = self.state.waits.lost() {
			return Poll::Ready(Err(err.clone()));
		}
		match self.open(dir, options) {
			Some(id) => Poll::Ready(Ok(id)),
			None => {
				self.state.waits.register_open(dir, waiter);
				Poll::Pending
			}
		}
	}

	/// Accept a stream the peer opened, or wait for it to open one
	///
	/// Accepting has no impact on flow control or the stream concurrency limits. Pending
	/// registers `waiter` until the peer opens a stream in `dir`. Streams the peer opened stay
	/// acceptable after the connection is lost, and only then does this fail. Use
	/// `&kio::Waiter::noop()` to poll without waiting.
	pub fn poll_accept(&mut self, waiter: &kio::Waiter, dir: Dir) -> Poll<Result<StreamId, Error>> {
		if let Some(id) = self.accept(dir) {
			return Poll::Ready(Ok(id));
		}
		if let Some(err) = self.state.waits.lost() {
			return Poll::Ready(Err(err.clone()));
		}
		self.state.waits.register_accept(dir, waiter);
		Poll::Pending
	}

	/// The number of streams that may have unacknowledged data.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn send_streams(&self) -> usize {
		self.state.send_streams
	}

	/// The number of remotely initiated open streams of a certain directionality.
	///
	/// Includes remotely initiated streams, which have not been accepted via [`poll_accept`](Self::poll_accept).
	/// These streams count against the configured concurrency limit.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn remote_open_streams(&self, dir: Dir) -> u64 {
		// total opened - total closed = total opened - ( total permitted - total permitted unclosed )
		self.state.next_remote[dir as usize]
			- (self.state.max_remote[dir as usize] - self.state.allocated_remote_count[dir as usize])
	}
}

impl StreamsState {
	/// Queue a datagram scheduled by `options`, within `budget` bytes of queued datagrams.
	///
	/// Returns whether it stayed queued rather than being evicted itself.
	///
	/// # Panics
	/// - when `options.group` was opened on another connection
	pub(crate) fn queue_datagram(
		&mut self,
		datagram: frame::OutgoingDatagram,
		options: send::Options<'_>,
		budget: usize,
	) -> bool {
		let group = options.group.map(|g| g.index(self.tag));
		let frame = datagram.size();
		self.waits.wake_transmit();
		let queued = self
			.pending
			.push_datagram(group, options.priority, datagram, frame, budget);
		self.wake_room();
		queued
	}

	/// Ready while the datagrams queued in `options.group`, or outside every group, hold less
	/// than `limit` frame bytes
	///
	/// # Panics
	/// - when `options.group` was opened on another connection
	pub(crate) fn poll_datagram_room(
		&mut self,
		waiter: &kio::Waiter,
		options: send::Options<'_>,
		limit: usize,
	) -> Poll<()> {
		let group = options.group.map(|g| g.index(self.tag));
		if self.pending.is_drained(group, limit) {
			return Poll::Ready(());
		}
		self.waits.register_room(waiter);
		Poll::Pending
	}

	/// Wake whoever waits in [`Self::poll_datagram_room`], if datagrams just left a queue that
	/// was over its limit
	#[inline]
	fn wake_room(&mut self) {
		if self.pending.take_drained() {
			self.waits.wake_room();
		}
	}

	/// Drop queued datagrams with a payload over `max_payload` bytes, returning whether any was.
	pub(crate) fn drop_oversized_datagrams(&mut self, max_payload: usize) -> bool {
		let dropped = self.pending.retain_datagrams(|datagram| {
			let keep = datagram.len() <= max_payload;
			if !keep {
				trace!(
					"dropping {} byte datagram violating {} byte limit",
					datagram.len(),
					max_payload
				);
			}
			keep
		});
		self.wake_room();
		dropped
	}

	/// Frame bytes queued datagrams hold against the send buffer.
	pub(crate) fn datagram_bytes(&self) -> usize {
		self.pending.datagram_bytes()
	}
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
enum StreamHalf {
	Send,
	Recv,
}

#[cfg(test)]
mod model;
