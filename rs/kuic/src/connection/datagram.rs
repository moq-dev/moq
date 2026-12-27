//! Unreliable datagrams: their handle, incoming buffer, and errors.

use std::{collections::VecDeque, io, task::Poll};

use bytes::{Buf, Bytes};
use thiserror::Error as ThisError;
use tracing::{debug, trace};

use super::{Error as ConnectionError, StreamsState, paths::PathData, rate::Bucket, send, spaces::PacketSpace};
use crate::{
	MAX_CID_SIZE, MAX_TRANSMIT_SIZE,
	cid_queue::CidQueue,
	frame::{Datagram, FrameStruct, OutgoingDatagram},
	transport,
	transport_parameters::TransportParameters,
};

/// API to control datagram traffic
pub struct Datagrams<'a> {
	pub(super) config: &'a transport::Config,
	pub(super) streams: &'a mut StreamsState,
	pub(super) incoming: &'a mut DatagramState,
	// What [`Self::max_size`] reads, only when asked: the path carrying data, and its peer's
	// connection IDs once it has one
	pub(super) path: &'a PathData,
	pub(super) rem_cids: Option<&'a CidQueue>,
	// The cap that may hold the path below what its controller paces, for [`Self::poll_ready`]
	pub(super) send_rate: Option<&'a Bucket>,
	pub(super) data: &'a PacketSpace,
	pub(super) peer_params: &'a TransportParameters,
}

impl Datagrams<'_> {
	/// Queue an unreliable datagram, scheduled by `options`
	///
	/// The datagram is scheduled like one of its group's streams at its priority: it waits
	/// behind higher priorities, goes ahead of a stream of equal priority, and spends the
	/// group's share of bytes. Without a group, it is ranked among the ungrouped streams, which
	/// go before every group.
	///
	/// Sending never blocks. While queued datagrams overflow
	/// [`datagram::Config::send_buffer`](crate::transport::datagram::Config::send_buffer),
	/// the oldest datagram of the lowest-priority group is dropped, and this datagram is dropped
	/// instead once it is the one to go.
	///
	/// Small leading chunks are stored inline. The remaining chunks are taken with
	/// [`Buf::copy_to_bytes`], so a chained header costs no copy of the final [`Bytes`] payload.
	///
	/// Fails with [`Error::ConnectionLost`] once the connection is lost, even while its close
	/// is still being written, [`Error::Unsupported`] when datagrams are disabled locally or by
	/// the peer, or [`Error::TooLarge`] when `data` exceeds [`max_size`](Self::max_size).
	///
	/// # Panics
	/// - when `options.group` was opened on another connection
	pub fn send(&mut self, data: impl Buf, options: send::Options<'_>) -> Result<(), Error> {
		if self.streams.waits.lost().is_some() {
			return Err(Error::ConnectionLost);
		}
		let max = self.max_size().ok_or(Error::Unsupported)?;
		let budget = self.config.datagram.send_buffer;
		// Checked before taking the payload, which copies whatever is not already `Bytes`.
		let len = data.remaining();
		if len > max || OutgoingDatagram::frame_size(len) > budget {
			return Err(Error::TooLarge);
		}
		let datagram = OutgoingDatagram::new(data);
		if !self.streams.queue_datagram(datagram, options, budget) {
			trace!("dropping outgoing datagram");
		}
		Ok(())
	}

	/// Discard queued datagrams that no longer fit the active path.
	pub(super) fn drop_oversized(&mut self) {
		let Some(max_datagram_size) = self.max_size() else {
			return;
		};
		self.streams.drop_oversized_datagrams(max_datagram_size);
	}

	/// Compute the maximum size of datagrams that may be passed to [`send`](Self::send)
	///
	/// Returns `None` if datagrams are unsupported by the peer or disabled locally.
	///
	/// This may change over the lifetime of a connection according to variation in the path MTU
	/// estimate. The peer can also enforce an arbitrarily small fixed limit, but if the peer's
	/// limit is large this is guaranteed to be a little over a kilobyte at minimum.
	///
	/// Not necessarily the maximum size of received datagrams.
	pub fn max_size(&self) -> Option<usize> {
		// Disabling datagrams locally disables both directions.
		self.config.datagram.receive_buffer?;
		// We use the conservative overhead bound for any packet number, reducing the budget by at
		// most 3 bytes, so that PN size fluctuations don't cause users sending maximum-size
		// datagrams to suffer avoidable packet loss.
		// A path the peer issued no connection ID for yet counts the longest it could
		let cid_len = self.rem_cids.map_or(MAX_CID_SIZE, |cids| cids.active().len());
		let overhead = self.data.overhead_1rtt(cid_len, 4);
		let max_size = Datagram::max_payload((self.path.current_mtu() as usize - overhead) as u64)?;
		let limit = Datagram::max_payload(self.peer_params.max_datagram_frame_size?.into_inner())?;
		Some(limit.min(max_size) as usize)
	}

	/// Receive an unreliable, unordered datagram, if one arrived
	pub(crate) fn recv(&mut self) -> Option<Bytes> {
		self.incoming.recv()
	}

	/// Receive an unreliable, unordered datagram, or wait for one to arrive
	///
	/// Datagrams that arrived stay receivable after the connection is lost, and only then does
	/// this fail. Use `&kio::Waiter::noop()` to poll without waiting.
	pub fn poll_recv(&mut self, waiter: &kio::Waiter) -> Poll<Result<Bytes, ConnectionError>> {
		if let Some(datagram) = self.recv() {
			return Poll::Ready(Ok(datagram));
		}
		let waits = &mut self.streams.waits;
		if let Some(err) = waits.lost() {
			return Poll::Ready(Err(err.clone()));
		}
		waits.register_datagram(waiter);
		Poll::Pending
	}

	/// Wait until a datagram sent with `options` would find little queued ahead of it
	///
	/// Ready while the datagrams of its group, or the ungrouped ones, hold less than a few
	/// bursts of what the connection sends: a few milliseconds of its rate, which is enough that
	/// it does not run dry before a waiter woken by one burst queues more. Other groups do not
	/// count, however much they queue, so none holds up another here. Pending registers `waiter`
	/// until enough of them were sent or dropped.
	///
	/// [`send`](Self::send) takes a datagram either way. This is for a sender with a queue of
	/// its own, which chooses there what to send next and what to drop. Fails once the
	/// connection is lost. Use `&kio::Waiter::noop()` to poll without waiting.
	///
	/// # Panics
	/// - when `options.group` was opened on another connection
	pub fn poll_ready(
		&mut self,
		waiter: &kio::Waiter,
		options: send::Options<'_>,
	) -> Poll<Result<(), ConnectionError>> {
		if let Some(err) = self.streams.waits.lost() {
			return Poll::Ready(Err(err.clone()));
		}
		// A capped path sends a millisecond of the cap, or a packet, when its controller would more.
		let mtu = u64::from(self.path.current_mtu());
		let capped = self.send_rate.map(|cap| (cap.rate() / 1000).max(mtu));
		let burst = [self.path.congestion.burst(), capped].into_iter().flatten().min();
		let limit = ready_limit(burst, self.config.datagram.send_buffer);
		self.streams.poll_datagram_room(waiter, options, limit).map(Ok)
	}

	/// Bytes available in the outgoing datagram buffer, which every send group shares
	///
	/// When greater than zero, [`send`](Self::send)ing a datagram of at most this size is
	/// guaranteed not to cause queued datagrams to be dropped.
	pub fn send_buffer_space(&self) -> usize {
		self.config
			.datagram
			.send_buffer
			.saturating_sub(self.streams.datagram_bytes())
			.saturating_sub(Datagram::SIZE_BOUND)
	}
}

/// Bursts a send group may have queued and still be ready for more datagrams.
///
/// A burst is a millisecond of the pacing rate, or one packet if that is more, and the pacer
/// lets out up to two milliseconds at once. Twice that leaves a waiter as long again to queue
/// more, or the connection would count as application-limited and stop probing for bandwidth.
const READY_BURSTS: u64 = 4;

/// Bytes of datagrams a send group may hold and still be ready for more, on a connection that
/// sends `burst` bytes back to back and queues up to `budget`.
///
/// Without a `burst` to go by, it is the most one transmit carries. Half of a smaller `budget`
/// leaves room for the datagram that comes next, so waiting never evicts the group's own.
pub(super) fn ready_limit(burst: Option<u64>, budget: usize) -> usize {
	let limit = burst.map_or(MAX_TRANSMIT_SIZE, |burst| {
		usize::try_from(burst.saturating_mul(READY_BURSTS)).unwrap_or(usize::MAX)
	});
	limit.min(budget / 2).max(1)
}

/// Why a datagram could not be sent
#[derive(Debug, ThisError, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
	/// The datagram is larger than the path, the peer's limit, or the send buffer allows
	#[error("datagram too large")]
	TooLarge,
	/// Datagrams are disabled locally or unsupported by the peer
	#[error("datagrams unsupported")]
	Unsupported,
	/// The connection was lost; [`Connection::poll_closed`](crate::connection::Connection::poll_closed)
	/// says why
	#[error("connection lost")]
	ConnectionLost,
}

impl From<Error> for io::Error {
	fn from(err: Error) -> Self {
		let kind = match err {
			Error::TooLarge => io::ErrorKind::InvalidInput,
			Error::Unsupported => io::ErrorKind::Unsupported,
			Error::ConnectionLost => io::ErrorKind::NotConnected,
		};
		Self::new(kind, err)
	}
}

/// Incoming datagrams; outgoing ones are scheduled with the streams.
#[derive(Default)]
pub(super) struct DatagramState {
	pub(super) incoming: DatagramBuffer,
}

impl DatagramState {
	/// Queue the payload `data` of a DATAGRAM frame within `window` bytes, dropping the oldest
	/// queued to make room, returning whether the queue was empty
	///
	/// One body out of line, which both routes call with the payload in registers: inlined into
	/// each, the copy and queue push inside it would get a second caller and move out of line.
	#[inline(never)]
	pub(super) fn received(&mut self, data: &[u8], window: usize) -> bool {
		let size_with_overhead = data.len() + size_of::<Datagram>();

		if size_with_overhead > window {
			// A valid frame can still exceed the local memory budget because of queue metadata.
			debug!("dropping datagram exceeding receive memory budget");
			return false;
		}

		let was_empty = self.incoming.is_empty();
		if self.incoming.memory_used() + size_with_overhead > window {
			self.evict_stale(size_with_overhead, window);
		}

		// The window charges only the payload, but a slice keeps its whole receive buffer alive,
		// so a peer sending tiny datagrams would otherwise hold a buffer for each.
		self.incoming.push_back(Datagram {
			data: Bytes::copy_from_slice(data),
		});
		was_empty
	}

	/// Drop the oldest queued datagrams until `size_with_overhead` more bytes fit in `window`
	#[cold]
	#[inline(never)]
	fn evict_stale(&mut self, size_with_overhead: usize, window: usize) {
		while self.incoming.memory_used() + size_with_overhead > window {
			debug!("dropping stale datagram");
			self.recv();
		}
	}

	pub(super) fn recv(&mut self) -> Option<Bytes> {
		let x = self.incoming.pop_front()?.data;
		Some(x)
	}
}

#[derive(Default)]
pub(super) struct DatagramBuffer {
	queue: VecDeque<Datagram>,
	payload_bytes: usize,
}

impl DatagramBuffer {
	fn push_back(&mut self, datagram: Datagram) {
		self.payload_bytes += datagram.data.len();
		self.queue.push_back(datagram);
	}

	fn pop_front(&mut self) -> Option<Datagram> {
		let datagram = self.queue.pop_front()?;
		self.payload_bytes -= datagram.data.len();
		Some(datagram)
	}

	fn memory_used(&self) -> usize {
		self.payload_bytes
			.saturating_add(self.queue.len() * size_of::<Datagram>())
	}

	pub(super) fn is_empty(&self) -> bool {
		self.queue.is_empty()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The room follows the rate, within one transmit of a sender without one and half the buffer.
	#[test]
	fn ready_limit_follows_the_burst() {
		assert_eq!(ready_limit(Some(4000), 1 << 20), 16_000);
		assert_eq!(ready_limit(None, 1 << 20), MAX_TRANSMIT_SIZE);
		assert_eq!(ready_limit(Some(u64::MAX), 1 << 20), 1 << 19);
		// An empty queue is ready, whatever the buffer.
		assert_eq!(ready_limit(Some(4000), 0), 1);
	}

	#[test]
	fn empty_frame_flood_limit() {
		let mut state = DatagramState::default();
		let datagram = Datagram { data: Bytes::new() };
		let window = 100;
		loop {
			let initial_count = state.incoming.queue.len();
			state.received(&datagram.data, window);
			assert!(state.incoming.queue.len() * size_of::<Datagram>() <= window);
			if state.incoming.queue.len() == initial_count {
				// Datagrams are getting dropped
				break;
			}
		}
	}

	/// The queue charges a datagram its own bytes, so however many tiny datagrams fill it, none
	/// keeps alive the receive batch it arrived in.
	#[test]
	fn tiny_datagrams_do_not_pin_their_batches() {
		const WINDOW: usize = 1024;
		let mut state = DatagramState::default();
		// Far past the window, so stale datagrams are dropped along the way.
		let batches: Vec<Bytes> = (0..WINDOW).map(|_| Bytes::from(vec![7u8; 4096])).collect();
		for batch in &batches {
			let datagram = Datagram { data: batch.slice(..1) };
			state.received(&datagram.data, WINDOW);
		}
		assert!(
			batches.into_iter().all(|batch| batch.is_unique()),
			"a queued datagram still points into its batch"
		);
		assert!(state.incoming.memory_used() <= WINDOW);
		assert_eq!(state.recv().unwrap(), &[7][..]);
	}
}
