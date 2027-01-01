use std::{
	collections::{BTreeSet, hash_map},
	convert::TryFrom,
	mem,
	num::NonZeroU64,
	ops::Range,
};

use bytes::BufMut;
use rustc_hash::{FxHashMap, FxHashSet};
use tracing::{debug, trace};

use super::{
	Asked, Next, Reader, Recv, Retransmits, Schedule, Send, SendState, StreamHalf, ThinRetransmits,
	admission::{self, Admission},
	lease::Rank,
	send::{End, Error, Stop},
};
use crate::{
	Dir, Duration, Instant, MAX_STREAM_COUNT, Rate, Side, StreamId, TransportError, VarInt,
	coding::{BufMutExt, FrameBuf},
	connection::ConnectionTag,
	connection::rate::Bucket,
	connection::stats::{CreditStats, FrameCounters, HeldStats, SendCreditStats},
	connection::waits::{Wait, Waits},
	frame::{self, FrameStruct, StreamMetaVec},
	range_set::RangeSet,
	transport_parameters::TransportParameters,
};

/// Late delivery evidence never shares the retransmit queue or its flow control.
/// Charge the entire outstanding span until removal, even as gaps close, so
/// selective ACKs and frame boundaries together stay linear in the send window.
#[derive(Default)]
pub(crate) struct Observations {
	by_stream: FxHashMap<StreamId, Observation>,
	bytes: u64,
}

struct Observation {
	offset: u64,
	sent: u64,
	charge: u64,
	acked: u64,
	ranges: RangeSet,
	report: Box<dyn FnMut(u64, u64) + std::marker::Send + Sync>,
}

impl Observations {
	pub(super) fn register(
		&mut self,
		id: StreamId,
		stream: &Send,
		offset: u64,
		window: u64,
		report: Box<dyn FnMut(u64, u64) + std::marker::Send + Sync>,
	) {
		let sent = stream.sent_len().min(offset);
		let start = stream.acked_len();
		// Even a one-byte stream costs an entry when a peer withholds every reset ACK.
		let charge = (sent.saturating_sub(start)).max(size_of::<Observation>() as u64);
		if start >= sent || charge > window.saturating_sub(self.bytes) || self.by_stream.contains_key(&id) {
			return;
		}
		let mut ranges = RangeSet::default();
		for range in stream.pending.acks.overlapping(start..sent) {
			ranges.insert(range.start.max(start)..range.end.min(sent));
		}
		self.bytes += charge;
		self.by_stream.insert(
			id,
			Observation {
				offset,
				sent,
				charge,
				acked: start,
				ranges,
				report,
			},
		);
	}

	fn ack(&mut self, frame: &frame::StreamMeta) {
		let Some(obs) = self.by_stream.get_mut(&frame.id) else {
			return;
		};
		let range = frame.offsets.start.max(obs.acked)..frame.offsets.end.min(obs.sent);
		if range.is_empty() {
			return;
		}
		obs.ranges.insert(range);
		if obs.ranges.min() == Some(obs.acked) {
			obs.acked = obs.ranges.pop_min().unwrap().end;
			(obs.report)(obs.offset - obs.sent, obs.offset - obs.acked);
			if obs.acked == obs.sent {
				self.remove(frame.id);
			}
		}
	}

	fn remove(&mut self, id: StreamId) {
		if let Some(obs) = self.by_stream.remove(&id) {
			self.bytes -= obs.charge;
		}
	}
}

pub(crate) struct StreamsState {
	pub(crate) observations: Option<Box<Observations>>,
	pub(super) side: Side,
	// Set of streams that are currently open, or could be immediately opened by the peer
	pub(super) send: FxHashMap<StreamId, Option<Box<Send>>>,
	/// How each send stream whose state is gone ended, and the ends of its acknowledged and
	/// transmitted prefixes, until the application releases its ID
	pub(super) ends: FxHashMap<StreamId, (End, u64, u64)>,
	/// Receive state by stream, `None` until a frame or the application first touches it
	pub(super) recv: FxHashMap<StreamId, Option<Box<Recv>>>,
	pub(super) next: [u64; 2],
	/// Maximum number of locally-initiated streams that may be opened over the lifetime of the
	/// connection so far, per direction
	pub(super) max: [u64; 2],
	/// Maximum number of remotely-initiated streams that may be opened over the lifetime of the
	/// connection so far, per direction
	pub(super) max_remote: [u64; 2],
	/// Highest `max_remote` sent in transport parameters or a `MAX_STREAMS` frame
	sent_max_remote: [u64; 2],
	/// Number of streams that we've given the peer permission to open and which aren't fully closed
	pub(super) allocated_remote_count: [u64; 2],
	/// Configured limit on the streams each side may have open. May be smaller than
	/// `allocated_remote_count` or `local_open` due to `set_max_concurrent` calls.
	max_concurrent: [u64; 2],
	/// Limit on the streams opened here in each direction, in place of `max_concurrent` once set
	max_local: Option<NonZeroU64>,
	/// Number of locally-initiated streams with either half's state still held
	pub(super) local_open: [u64; 2],
	/// Lowest remotely-initiated stream index that haven't actually been opened by the peer
	pub(super) next_remote: [u64; 2],
	/// Remotely-initiated stream indices below `next_remote` that a later index opened and no frame
	/// or accept has touched, so they hold no slot yet
	///
	/// A single frame may skip any number of indices up to the limit we granted, and a slot each
	/// would let one packet allocate that whole window. These are open, not closed: a slot is
	/// made on their first frame, or when the application accepts them.
	pub(super) skipped: [RangeSet; 2],
	// Next to report to the application, once opened
	pub(super) next_reported_remote: [u64; 2],
	/// Number of outbound streams
	///
	/// This differs from `self.send.len()` in that it does not include streams that the peer is
	/// permitted to open but which have not yet been opened.
	pub(super) send_streams: usize,
	/// Streams with outgoing data queued and outgoing datagrams, in the order to send them
	pub(super) pending: Schedule<StreamId, frame::OutgoingDatagram>,

	/// The waiters on the streams and the connection, woken as their state changes
	pub(crate) waits: Waits,
	/// Writers waiting for connection-level flow control or send window space, in priority order,
	/// and the credit granted to the ones woken
	pub(super) admission: Admission,
	/// An acknowledgement freed send window or a stream since the last [`Self::end_ack_batch`]
	pub(super) credit_freed: bool,
	/// Connection-level flow control budget dictated by the peer
	pub(super) max_data: u64,
	/// The initial receive window
	pub(super) receive_window: u64,
	/// Limit on incoming data, which is transmitted through `MAX_DATA` frames
	///
	/// Never past `window_max_data`, and equal to it unless a receive rate cap holds it back.
	pub(super) local_max_data: u64,
	/// The limit the receive window alone allows: the memory the peer's data may occupy
	pub(super) window_max_data: u64,
	/// Paces `local_max_data` and admits datagrams, while the peer's sending is capped
	receive_rate: Option<Bucket>,
	/// The last value of `MAX_DATA` which had been queued for transmission in
	/// an outgoing `MAX_DATA` frame
	sent_max_data: VarInt,
	/// Sum of written offsets, counting reset streams at their final size.
	pub(super) data_sent: u64,
	/// Sum of end offsets of all receive streams. Includes gaps, so it's an upper bound.
	pub(super) data_recvd: u64,
	/// Bytes leased from receive streams, taken or not, whose connection credit the application
	/// has not released yet
	pub(super) held: u64,
	/// Leased or paused receive streams that may hold connection credit, in eviction order: every
	/// such stream, and possibly some that no longer do, dropped as the stuck pass reaches them
	pub(super) ranks: BTreeSet<Rank>,
	/// Streams evicted to free a stuck receive window, ever
	pub(super) evicted: u64,
	/// The most credit the peer has had spent at once
	pub(super) peak_spent: u64,
	/// Receive streams whose reader may progress without new credit, which holds eviction off:
	/// every such stream, and possibly some that no longer are, trimmed by the stuck pass
	pub(super) unlooked: FxHashSet<StreamId>,
	/// A stuck pass waited on a lease out with its reader, so handing it back reruns the pass
	pub(super) stuck_waiting: bool,
	/// Credit still held by evicted readers that have not stopped their streams, which holds
	/// further eviction off
	pub(super) evicted_held: u64,
	/// Streams the stuck pass has looked at, to prove it stays cheap
	#[cfg(test)]
	pub(super) scans: usize,
	/// Which connection the send groups, offsets, and leases handed out here belong to
	pub(super) tag: ConnectionTag,
	/// Total quantity of outgoing data retained in send buffers, including acknowledged data
	pub(super) buffered_data: u64,
	/// Configured upper bound for `buffered_data`.
	///
	/// Note this may be less than `buffered_data` if the user has set a new value.
	pub(super) send_window: u64,
	/// Configured upper bound for how much unacked data the peer can send us per stream
	pub(super) stream_receive_window: u64,
	/// The stream receive windows our transport parameters announced, by direction, which are the
	/// credit new streams start with whatever [`stream_receive_window`](Self::stream_receive_window)
	/// became since
	pub(super) initial_window: [u64; 2],
	/// The largest stream receive window ever in force, which bounds the credit a stream may
	/// still hold after the window shrinks
	peak_stream_receive_window: u64,

	// Pertinent state from the TransportParameters supplied by the peer
	initial_max_stream_data_uni: VarInt,
	initial_max_stream_data_bidi_local: VarInt,
	initial_max_stream_data_bidi_remote: VarInt,
	/// Whether the peer accepts RESET_STREAM_AT
	pub(super) peer_reset_stream_at: bool,
	/// Whether frames reach the peer in the order they were written (QMux), which forbids a
	/// RESET_STREAM_AT ahead of the data below its Reliable Size
	ordered: bool,

	/// The shrink to be applied to local_max_data when receive_window is shrunk
	receive_window_shrink_debt: u64,
	/// Whether the locally-initiated stream limit has been hit, per direction
	pub(super) streams_blocked: [bool; 2],
	/// Whether an open was refused since the stream limit last rose, per direction
	pub(super) open_refused: [bool; 2],
	/// The code of the quiesce that began, which ends every stream opened since
	///
	/// Boxed so every connection, few of which ever quiesce, holds only a pointer. Deleted with
	/// the rest of the quiesce once Chrome no longer needs it
	/// (`quest/parked/chromium-close-quiesce.md`).
	pub(super) quiesce: Option<Box<VarInt>>,
	/// Value of `max_data` for which a `DATA_BLOCKED` frame was most recently queued
	///
	/// A new frame is only queued once the peer has raised the limit.
	pub(super) data_blocked_limit: Option<u64>,
	/// Episodes and time a writer spent blocked on the peer's connection credit
	pub(super) send_stalls: SendStalls,
	/// Time the peer had the receive window spent while eviction waited
	pub(super) holds: Holds,
}

/// The receiver's holds: the peer has spent the whole window and the stuck pass evicts nothing,
/// waiting on a reader or on an evicted stream's stop
///
/// The last pass names the holder, and time accrues whenever the connection is driven with a
/// `now` while the window stays spent, so it trails a hold in progress by at most one call.
#[derive(Debug, Default)]
pub(super) struct Holds {
	/// What the last stuck pass waited on, if it found the window spent
	pub(super) by: Option<Holder>,
	/// The holder at the last `now`, up to which `stats` counts
	since: Option<(Instant, Holder)>,
	stats: HeldStats,
}

/// What holds eviction off while the receive window is spent
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Holder {
	/// A reader may progress without new credit
	Readers,
	/// An evicted reader has yet to stop its stream
	Evicted,
}

/// The sender's waits on the peer's connection-level credit (`MAX_DATA`)
///
/// An episode starts when a write blocks with every credited byte sent, and ends once the peer
/// raises the limit, no writer waits any more, or the connection closes. Time accrues whenever
/// the connection is driven with a `now`, so it trails a wait in progress by at most one call.
#[derive(Debug, Default)]
pub(super) struct SendStalls {
	/// Episodes started, the one in progress included
	count: u64,
	/// Time blocked, up to the episode's last observation
	total: Duration,
	episode: Episode,
}

/// Where the current wait on the peer's credit stands
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Episode {
	/// No writer waits on the peer's credit
	#[default]
	Clear,
	/// A write blocked, and no `now` has seen it yet
	Blocked,
	/// A writer still waited at this `now`, up to which `total` counts
	Since(Instant),
}

impl StreamsState {
	pub(crate) fn new(
		side: Side,
		max_remote_uni: VarInt,
		max_remote_bi: VarInt,
		send_window: u64,
		receive_window: VarInt,
		stream_receive_window: VarInt,
	) -> Self {
		Self {
			side,
			send: FxHashMap::default(),
			ends: FxHashMap::default(),
			observations: Default::default(),
			recv: FxHashMap::default(),
			next: [0, 0],
			max: [0, 0],
			max_remote: [max_remote_bi.into(), max_remote_uni.into()],
			sent_max_remote: [max_remote_bi.into(), max_remote_uni.into()],
			allocated_remote_count: [max_remote_bi.into(), max_remote_uni.into()],
			max_concurrent: [max_remote_bi.into(), max_remote_uni.into()],
			max_local: None,
			local_open: [0, 0],
			next_remote: [0, 0],
			skipped: Default::default(),
			next_reported_remote: [0, 0],
			send_streams: 0,
			pending: Schedule::new(),
			waits: Waits::default(),
			admission: Admission::default(),
			credit_freed: false,
			max_data: 0,
			receive_window: receive_window.into(),
			local_max_data: receive_window.into(),
			window_max_data: receive_window.into(),
			receive_rate: None,
			sent_max_data: receive_window,
			data_sent: 0,
			data_recvd: 0,
			held: 0,
			evicted: 0,
			peak_spent: 0,
			unlooked: FxHashSet::default(),
			stuck_waiting: false,
			evicted_held: 0,
			#[cfg(test)]
			scans: 0,
			ranks: BTreeSet::new(),
			tag: ConnectionTag::next(),
			buffered_data: 0,
			send_window,
			stream_receive_window: stream_receive_window.into(),
			initial_window: [stream_receive_window.into(); 2],
			peak_stream_receive_window: stream_receive_window.into(),
			initial_max_stream_data_uni: 0u32.into(),
			initial_max_stream_data_bidi_local: 0u32.into(),
			initial_max_stream_data_bidi_remote: 0u32.into(),
			peer_reset_stream_at: false,
			ordered: false,
			receive_window_shrink_debt: 0,
			streams_blocked: [false, false],
			open_refused: [false, false],
			quiesce: None,
			data_blocked_limit: None,
			send_stalls: SendStalls::default(),
			holds: Holds::default(),
		}
	}

	/// The transport parameters announce `window` for bidirectional streams
	pub(crate) fn set_initial_bidi_window(&mut self, window: VarInt) {
		self.initial_window[Dir::Bi as usize] = window.into();
	}

	/// Frames reach the peer in the order they are written, as on QMux's byte stream
	pub(crate) fn set_ordered(&mut self) {
		self.ordered = true;
	}

	/// Whether a reset may go out before the data below its Reliable Size: only to a peer that
	/// accepts RESET_STREAM_AT, over a transport that reassembles, since an ordered one would
	/// deliver the Reliable Size ahead of the bytes it promises
	pub(super) fn reset_ahead(&self) -> bool {
		self.peer_reset_stream_at && !self.ordered
	}

	pub(crate) fn set_params(&mut self, params: &TransportParameters) {
		self.initial_max_stream_data_uni = params.initial_max_stream_data_uni;
		self.initial_max_stream_data_bidi_local = params.initial_max_stream_data_bidi_local;
		self.initial_max_stream_data_bidi_remote = params.initial_max_stream_data_bidi_remote;
		self.peer_reset_stream_at = params.reset_stream_at;
		for (dir, count) in [
			(Dir::Bi, params.initial_max_streams_bidi),
			(Dir::Uni, params.initial_max_streams_uni),
		] {
			let count = count.into();
			// A caller can attempt an open before the peer's limit is known. A raised limit also
			// drops the STREAMS_BLOCKED owed for the old one, as MAX_STREAMS does.
			if count > self.max[dir as usize] {
				self.streams_blocked[dir as usize] = false;
				if mem::take(&mut self.open_refused[dir as usize]) {
					self.waits.wake_open(dir);
				}
			}
			self.max[dir as usize] = count;
		}
		self.received_max_data(params.initial_max_data);
	}

	/// Ensure we have space for at least a full flow control window of remotely-initiated streams
	/// to be open, and notify the peer if the window has moved
	fn ensure_remote_streams(&mut self, dir: Dir) {
		// RFC 9000 caps a stream count at 2^60: a peer refuses a larger MAX_STREAMS.
		let new_count = self.max_concurrent[dir as usize]
			.saturating_sub(self.allocated_remote_count[dir as usize])
			.min(MAX_STREAM_COUNT.saturating_sub(self.max_remote[dir as usize]));
		self.allocated_remote_count[dir as usize] += new_count;
		self.max_remote[dir as usize] += new_count;
	}

	/// Process incoming stream frame
	///
	/// If successful, returns whether a `MAX_DATA` frame needs to be transmitted
	pub(crate) fn received(&mut self, frame: frame::Stream, pending: &mut Retransmits) -> Result<bool, TransportError> {
		let id = frame.id;
		self.validate_receive_id(id).inspect_err(|_| {
			debug!("received illegal STREAM frame");
		})?;

		self.insert_remote(id);

		let Some(rs) = self
			.recv
			.get_mut(&id)
			.map(|opt| get_or_insert_recv(opt, &self.initial_window, id))
		else {
			trace!("dropping frame for closed stream");
			return Ok(false);
		};

		if !rs.is_receiving() {
			trace!("dropping frame for finished stream");
			return Ok(false);
		}

		let fin = frame.fin;
		let (new_bytes, closed) = rs.ingest(frame, self.data_recvd, self.local_max_data)?;
		if fin {
			pending.drop_max_stream_data(id);
			self.waits.wake_ended();
		}
		let (stopped, evicted) = (rs.reader != Reader::Reading, rs.reader.is_evicted());
		let rank = (!stopped).then(|| rs.arrived(id)).flatten();
		self.spend(new_bytes);

		let transmit = if !stopped {
			self.waits.wake(id, Wait::Read);
			self.ranks.extend(rank);
			self.unlooked.insert(id);
			// Credit released while the peer still had room may not have been worth a frame
			// then; it is now that the peer is about to block.
			self.max_data_due()
		} else {
			// Stopped streams become closed instantly on FIN, so check whether we need to clean up.
			// An evicted one waits for the application's stop, which still holds its lease.
			if closed && !evicted {
				let rs = self.recv.remove(&id).flatten().unwrap();
				// Its stop already discarded the lease, so this returns no credit.
				let _ = self.stream_recv_freed(id, rs);
			}

			// We don't buffer data on stopped streams, so issue flow control credit immediately
			self.add_read_credits(new_bytes)
		};
		if new_bytes == 0 {
			// Neither spent nor returned credit, so a stuck window stays as it was, and a peer at
			// its limit cannot make every repeated frame pay for a scan of every stream.
			return Ok(transmit);
		}
		Ok(self.evict_after_arrival(transmit, pending))
	}

	/// Count `new_bytes` of connection credit the peer spent, charging them to any rate cap.
	fn spend(&mut self, new_bytes: u64) {
		self.data_recvd = self.data_recvd.saturating_add(new_bytes);
		if let Some(bucket) = &mut self.receive_rate {
			bucket.charge(new_bytes);
		}
		// Credit only returns between arrivals, so an arrival is when the most is spent. A shrink
		// leaves the advertised limit in place as debt, so that credit is still outstanding.
		let spent = self
			.data_recvd
			.saturating_add(self.receive_window)
			.saturating_add(self.receive_window_shrink_debt)
			.saturating_sub(self.window_max_data);
		self.peak_spent = self.peak_spent.max(spent);
	}

	/// Rerun the stuck check after an arrival, which may spend the last of the window or return
	/// credit that only pays shrink debt, adding any `MAX_DATA` it frees to `transmit`.
	fn evict_after_arrival(&mut self, transmit: bool, pending: &mut Retransmits) -> bool {
		let evicted = self.evict_if_stuck(pending);
		transmit || evicted.unwrap_or(false)
	}

	/// Process incoming RESET_STREAM frame
	///
	/// If successful, returns whether a `MAX_DATA` frame needs to be transmitted
	pub(crate) fn received_reset(
		&mut self,
		frame: frame::ResetStream,
		pending: &mut Retransmits,
	) -> Result<bool, TransportError> {
		let frame::ResetStream {
			id,
			error_code,
			final_offset,
			reliable_size,
		} = frame;
		if reliable_size > Some(final_offset) {
			return Err(TransportError::FRAME_ENCODING_ERROR("reliable size exceeds final size"));
		}
		self.validate_receive_id(id).inspect_err(|_| {
			debug!("received illegal RESET_STREAM frame");
		})?;

		self.insert_remote(id);

		let Some(rs) = self
			.recv
			.get_mut(&id)
			.map(|opt| get_or_insert_recv(opt, &self.initial_window, id))
		else {
			trace!("received RESET_STREAM on closed stream");
			return Ok(false);
		};

		// State transition
		let reliable_size = reliable_size.map_or(0, u64::from);
		let Some((new_bytes, freed)) = rs.reset(
			error_code,
			final_offset,
			reliable_size,
			self.data_recvd,
			self.local_max_data,
		)?
		else {
			// Redundant reset
			return Ok(false);
		};
		pending.drop_max_stream_data(id);
		self.waits.wake_ended();
		let (stopped, evicted) = (rs.reader != Reader::Reading, rs.reader.is_evicted());
		let rank = (!stopped).then(|| rs.arrived(id)).flatten();
		self.spend(new_bytes);
		let credit = if stopped {
			// Stopped streams should be disposed immediately on reset, and have already returned
			// read credits up to their highest offset. An evicted one waits for its stop.
			if !evicted {
				let rs = self.recv.remove(&id).flatten().unwrap();
				// Its stop already discarded the lease, so this returns no credit.
				let _ = self.stream_recv_freed(id, rs);
			}
			new_bytes
		} else {
			self.waits.wake(id, Wait::Read);
			self.ranks.extend(rank);
			self.unlooked.insert(id);
			freed
		};

		// Update connection-level flow control
		let transmit = match credit {
			0 => false,
			credit => self.add_read_credits(credit),
		};
		if new_bytes == 0 && credit == 0 {
			return Ok(transmit);
		}
		Ok(self.evict_after_arrival(transmit, pending))
	}

	/// The streams this endpoint sends on that a quiesce ends, except `keep` and those the
	/// application has yet to accept. A stream stays until the peer acknowledged its end.
	pub(crate) fn sending(&self, keep: &FxHashSet<StreamId>) -> Vec<StreamId> {
		self.send
			.keys()
			.filter(|&id| {
				let unaccepted =
					id.initiator() != self.side && id.index() >= self.next_reported_remote[Dir::Bi as usize];
				!keep.contains(id) && !unaccepted
			})
			.copied()
			.collect()
	}

	/// Whether a quiesce still has `id` to reset: not reset yet, nor released by its
	/// application, which left it to finish
	pub(crate) fn resettable(&self, id: StreamId) -> bool {
		let send = self.send.get(&id).and_then(|slot| slot.as_ref());
		send.is_some_and(|send| !send.is_reset() && !send.released)
	}

	/// The streams a quiesce stopped, which the peer has not stopped since, each with its code
	pub(crate) fn quiesced(&self) -> Vec<(StreamId, VarInt)> {
		self.send
			.iter()
			.filter_map(|(&id, slot)| match slot.as_ref()?.stopped {
				Some(Stop::Quiesce(code)) => Some((id, code)),
				_ => None,
			})
			.collect()
	}

	/// Have a writer of `id` see the stream stopped with `code`, as a peer's stop would end it,
	/// so a quiesce can end it behind the writer's back, returning whether data written to it is
	/// still unacknowledged, which a reset or release since then still delivers.
	///
	/// A writer's own reset from then on keeps what was written and is held for
	/// [`Self::release_quiesced_resets`].
	pub(crate) fn stop_for_writer(&mut self, id: StreamId, code: VarInt) -> bool {
		let max_data = self.max_send_data(id);
		let Some(slot) = self.send.get_mut(&id) else {
			return false;
		};
		let send = slot.get_or_insert_with(|| Send::new(max_data));
		if !send.is_reset() && !send.released && send.stopped.is_none() {
			send.stopped = Some(Stop::Quiesce(code));
			self.waits.wake(id, Wait::Write);
			self.waits.wake(id, Wait::End);
		}
		!send.pending.is_fully_acked()
	}

	/// Have a quiesce that began with `code` end every stream opened from now on, as
	/// [`Self::open_quiesced`] does
	pub(crate) fn begin_quiesce(&mut self, code: VarInt) {
		self.quiesce.get_or_insert_with(|| Box::new(code));
	}

	/// End `id`, opened after a quiesce began with `code`: its writer sees it stopped, and only
	/// its reset goes out, so the peer never reads a byte of it, a header included.
	// Off the open path every connection runs: only a closing WebTransport session reaches it.
	#[cold]
	#[inline(never)]
	pub(super) fn open_quiesced(&mut self, id: StreamId, code: VarInt, pending: &mut Retransmits) {
		let max_data = self.max_send_data(id);
		let send = self
			.send
			.get_mut(&id)
			.expect("an opened stream")
			.get_or_insert_with(|| Send::new(max_data));
		// Nothing was written, so the reset goes out at once.
		let reset = send.reset(code, 0, true, &mut self.data_sent);
		send.stopped = Some(Stop::Quiesce(code));
		self.pending.remove(&mut send.slot);
		pending
			.reset_stream
			.extend(reset.map(|reliable_size| (id, reliable_size)));
		self.waits.wake_transmit();
	}

	/// Send every reset held since its stream was quiesced
	pub(crate) fn release_quiesced_resets(&mut self, pending: &mut Retransmits) {
		let mut queued = false;
		for (&id, slot) in &mut self.send {
			if let Some(reliable_size) = slot.as_mut().and_then(|send| send.take_quiesced_reset()) {
				pending.reset_stream.insert(id, reliable_size);
				queued = true;
			}
		}
		if queued {
			self.waits.wake_transmit();
		}
	}

	/// Ask the peer with STOP_SENDING to end every stream it may still send on, except `keep`
	/// and those the application has yet to accept, returning whether any of them is still open.
	///
	/// A stream is asked once, and a stream the application already stopped was asked by its stop.
	/// The readers keep reading: each stream ends with the peer's reset or FIN as usual. A stream
	/// waiting to be accepted counts as open, since only the application can tell whether to keep it.
	pub(crate) fn quiesce(&mut self, pending: &mut Retransmits, code: VarInt, keep: &FxHashSet<StreamId>) -> bool {
		let mut asked = false;
		// A stream opened implicitly and never touched is open, and unaccepted.
		let mut open = self.skipped.iter().any(|skipped| !skipped.is_empty());
		for (&id, slot) in &mut self.recv {
			if keep.contains(&id) {
				continue;
			}
			// Before its final size: a bidirectional stream's send half stays open after the peer
			// ended its own, and only once accepted does the quiesce see it. Only the application
			// can tell whether to keep it, so it gets no state and no STOP_SENDING.
			if id.initiator() != self.side && id.index() >= self.next_reported_remote[id.dir() as usize] {
				open = true;
				continue;
			}
			let rs = get_or_insert_recv(slot, &self.initial_window, id);
			if !rs.final_offset_unknown() {
				continue;
			}
			open = true;
			if rs.reader == Reader::Stopped || rs.asked != Asked::No {
				continue;
			}
			rs.asked = Asked::Owed;
			pending.stop_sending.push(frame::StopSending { id, error_code: code });
			asked = true;
		}
		if asked {
			self.waits.wake_transmit();
		}
		open
	}

	/// Process incoming `STOP_SENDING` frame
	///
	/// Returns the Reliable Size of 0 for a reset to send now, since the peer will not read the
	/// data a reset still delivers: one already reset, or one a quiesce stopped and nobody reset.
	pub(crate) fn received_stop_sending(
		&mut self,
		id: StreamId,
		error_code: VarInt,
		pending: &mut Retransmits,
	) -> Result<Option<u64>, TransportError> {
		self.validate_send_id(id).inspect_err(|_| {
			debug!("received illegal STOP_SENDING frame");
		})?;

		self.insert_remote(id);

		let max_send_data = self.max_send_data(id);
		let Some(stream_opt) = self.send.get_mut(&id) else {
			return Ok(None);
		};
		let stream = stream_opt.get_or_insert_with(|| Send::new(max_send_data));

		pending.drop_stream_data_blocked(id);
		self.admission.remove(id, &mut stream.blocked);
		// A stream a quiesce stopped is reset by the quiesce, which the peer's stop replaces: it
		// reads nothing more, so it is reset now, keeping nothing.
		let quiesced = match stream.stopped {
			Some(Stop::Quiesce(code)) if !stream.is_reset() && !stream.released => Some(code),
			_ => None,
		};
		let stopped = stream.try_stop(error_code);
		let buffered = stream.pending.buffered();
		let reset = match quiesced {
			Some(code) => stream.reset(code, 0, self.peer_reset_stream_at && !self.ordered, &mut self.data_sent),
			None => stream.abandon_reliable(),
		};
		self.buffered_data -= buffered - stream.pending.buffered();
		if reset.is_some() {
			// The reset dropped what the peer had yet to acknowledge, which a quiesce waits for.
			self.waits.wake_ended();
		}
		let waiting = stream.take_waiting();
		if !stream.is_pending() {
			self.pending.remove(&mut stream.slot);
		}
		if stopped {
			self.waits.wake(id, Wait::Write);
			self.waits.wake(id, Wait::End);
		}
		if waiting {
			self.waits.wake(id, Wait::Acked);
		}
		self.distribute();
		Ok(reset)
	}

	/// Handle acknowledgement of a reset frame sent while the Reliable Size was `reliable_size`
	pub(crate) fn reset_acked(&mut self, id: StreamId, reliable_size: u64, pending: &mut Retransmits) {
		let hash_map::Entry::Occupied(mut e) = self.send.entry(id) else {
			return;
		};
		// A reliable reset lingers until the data below its Reliable Size is acknowledged too, and
		// one since shrunk by STOP_SENDING until its replacement is
		if e.get_mut().as_mut().is_some_and(|s| s.reset_acked(reliable_size)) {
			pending.drop_reset(id);
			if let (_, Some(stream)) = e.remove_entry() {
				self.send_freed(id, stream);
			}
			self.stream_freed(id, StreamHalf::Send);
		}
	}

	/// Handle acknowledgement of `id`'s STOP_SENDING, which may be the last its slot waited for
	pub(crate) fn stop_sending_acked(&mut self, id: StreamId) {
		let Some(slot) = self.recv.get_mut(&id) else {
			return;
		};
		let Some(rs) = slot.as_deref_mut() else {
			return;
		};
		rs.asked = Asked::Acked;
		if rs.reader == Reader::Stopped && !rs.final_offset_unknown() {
			let rs = self.recv.remove(&id).flatten().expect("found above");
			// Its stop already discarded the lease, so this returns no credit.
			let _ = self.stream_recv_freed(id, rs);
		}
	}

	/// Whether `id` still owes the peer a STOP_SENDING
	///
	/// `false` once a closed connection discarded the stream.
	pub(crate) fn owes_stop_sending(&self, id: StreamId) -> bool {
		self.recv
			.get(&id)
			.and_then(|s| s.as_deref())
			.is_some_and(|s| s.asked == Asked::Owed)
	}

	/// Whether any stream data or datagram is queued, regardless of control frames
	#[cfg(test)]
	pub(crate) fn can_send_stream_data(&self) -> bool {
		!self.pending.is_empty()
	}

	/// Whether [`Self::write_frames`] would write a frame into `space` bytes: any queued
	/// stream, or a queued datagram whose frame fits
	pub(crate) fn can_send_frames(&self, space: usize) -> bool {
		self.pending.can_send(space)
	}

	/// Whether a STREAMS_BLOCKED is owed that the connection's pending frames do not show yet
	pub(crate) fn owes_streams_blocked(&self) -> bool {
		self.streams_blocked.contains(&true)
	}

	/// The offset just past the data received so far on `id`
	///
	/// `None` if `id` cannot receive data now, such as a closed stream or our own
	/// unidirectional one. On an ordered transport, data at any other offset is a protocol
	/// violation.
	pub(crate) fn rx_offset(&self, id: StreamId) -> Option<u64> {
		// A peer stream not opened yet, or opened implicitly and untouched, starts at offset 0 too
		if id.initiator() != self.side
			&& (id.index() >= self.next_remote[id.dir() as usize]
				|| self.skipped[id.dir() as usize].contains(id.index()))
		{
			return Some(0);
		}
		let recv = self.recv.get(&id)?;
		// Present but unopened: the peer may send on it, starting at offset 0
		Some(recv.as_ref().map_or(0, |r| r.data_end))
	}

	/// Whether MAX_STREAM_DATA frames could be sent for stream `id`
	///
	/// What makes this false also drops the frame from the connection's pending ones, as with the
	/// two below.
	pub(crate) fn can_send_flow_control(&self, id: StreamId) -> bool {
		self.recv
			.get(&id)
			.and_then(|s| s.as_deref())
			.is_some_and(|s| s.can_send_flow_control())
	}

	/// Count a write that just blocked with all the peer's connection credit spent, returning
	/// whether it starts an episode
	pub(super) fn send_stalled(&mut self) -> bool {
		let stalls = &mut self.send_stalls;
		if stalls.episode != Episode::Clear {
			return false;
		}
		stalls.count += 1;
		stalls.episode = Episode::Blocked;
		true
	}

	/// Accrue the time a writer has waited on the peer's connection credit, and the time the peer
	/// had the receive window spent while eviction waited, up to `now`
	///
	/// Called wherever the connection is driven with a `now`: after it handles what it received
	/// or a timeout, before it transmits, and once it closes, which ends both.
	// Forced inline for `wire_decode[frames_16/packets_64]`: a per-packet leaf the one-path
	// route inlined as its only caller, which the many-path route's second call moves out of line
	#[inline(always)]
	pub(crate) fn observe_credit(&mut self, now: Instant, closed: bool) {
		// The usual case: a clear episode stays clear, and nothing is held without a holder of a
		// spent window
		let spent = !closed && self.window_max_data <= self.data_recvd;
		if self.send_stalls.episode == Episode::Clear
			&& self.holds.since.is_none()
			&& (!spent || self.holds.by.is_none())
		{
			return;
		}
		self.accrue_credit(now, closed);
	}

	// Apart from the check above, which every drive of the connection runs (counted: as one
	// function, `receive_lease_counted::read/streams_1[packets_2]` runs 0.12% more instructions;
	// `#[inline(never)]` here saved under 0.1%, so the compiler keeps the choice)
	fn accrue_credit(&mut self, now: Instant, closed: bool) {
		let waiting = !closed && self.data_sent == self.max_data && self.admission.any_blocked();
		let stalls = &mut self.send_stalls;
		if let Episode::Since(since) = stalls.episode {
			stalls.total += now.saturating_duration_since(since);
		}
		stalls.episode = match stalls.episode {
			Episode::Blocked | Episode::Since(_) if waiting => Episode::Since(now),
			_ => Episode::Clear,
		};

		let holds = &mut self.holds;
		if let Some((since, holder)) = holds.since {
			let total = match holder {
				Holder::Readers => &mut holds.stats.readers,
				Holder::Evicted => &mut holds.stats.evicted,
			};
			*total += now.saturating_duration_since(since);
		}
		// Only an arrival spends the window, and every arrival reruns the stuck pass, so a
		// spent window's holder is the last pass's. Recomputed: passed in, the body inlines back
		// and that row counts the same 0.12% more.
		let spent = !closed && self.window_max_data <= self.data_recvd;
		holds.since = holds.by.filter(|_| spent).map(|holder| (now, holder));
	}

	pub(crate) fn send_credit_stats(&self) -> SendCreditStats {
		SendCreditStats {
			stalls: self.send_stalls.count,
			stalled: self.send_stalls.total,
		}
	}

	/// Whether a `DATA_BLOCKED` frame could be sent
	pub(crate) fn can_send_data_blocked(&self) -> bool {
		self.data_sent == self.max_data && self.data_blocked_limit == Some(self.max_data)
	}

	/// Limit to send in a `STREAM_DATA_BLOCKED` frame for stream `id`, if one could be sent
	///
	/// `None` if the stream is no longer writable, was stopped by the peer, or the peer has raised
	/// the limit since the frame was queued.
	pub(crate) fn stream_data_blocked_limit(&self, id: StreamId) -> Option<u64> {
		let stream = self.send.get(&id)?.as_ref()?;
		stream
			.data_blocked_limit
			.filter(|&limit| stream.is_writable() && !stream.peer_stopped() && limit == stream.max_data)
	}

	/// Whether a queued RESET_STREAM for stream `id` would still be written
	///
	/// `false` once the stream is freed, such as when a lost reset is requeued after its
	/// replacement was acknowledged.
	pub(crate) fn can_send_reset(&self, id: StreamId) -> bool {
		self.send
			.get(&id)
			.and_then(|s| s.as_ref())
			.is_some_and(|s| s.reliable_size().is_some())
	}

	/// Write the stream control frames `pending` queued that still apply, as many as fit
	pub(in crate::connection) fn write_control_frames(
		&mut self,
		buf: &mut impl FrameBuf,
		pending: &mut Retransmits,
		retransmits: &mut ThinRetransmits,
		stats: &mut FrameCounters,
		max_size: usize,
	) {
		// Most packets carry none, so this is all they pay. Only the body drains these queues, and
		// it resets `pending` once it is empty; QUIC's other frames can defer that to `can_send`.
		if pending.reset_stream.is_empty()
			&& pending.stop_sending.is_empty()
			&& !pending.max_data
			&& pending.max_stream_data.is_empty()
			&& pending.max_stream_id == [false; 2]
			&& pending.streams_blocked == [false; 2]
			&& self.streams_blocked == [false; 2]
			&& !pending.data_blocked
			&& pending.stream_data_blocked.is_empty()
		{
			return;
		}
		self.write_pending_control_frames(buf, pending, retransmits, stats, max_size);
	}

	// Out of line, so only the check above joins each packet's path (counted:
	// `send_write_size::streams_1[bytes_64]` runs 0.31% more instructions with it inline)
	#[inline(never)]
	fn write_pending_control_frames(
		&mut self,
		buf: &mut impl FrameBuf,
		pending: &mut Retransmits,
		retransmits: &mut ThinRetransmits,
		stats: &mut FrameCounters,
		max_size: usize,
	) {
		// RESET_STREAM
		let at = self.peer_reset_stream_at;
		while buf.len() + frame::ResetStream::SIZE_BOUND < max_size {
			let Some((id, _)) = pending.reset_stream.pop_first() else {
				break;
			};
			let Some(stream) = self.send.get(&id).and_then(|s| s.as_ref()) else {
				continue;
			};
			let (Some(frame), Some(reliable_size)) = (stream.reset_frame(id, at), stream.reliable_size()) else {
				continue;
			};
			trace!(stream = %id, reliable_size = ?frame.reliable_size, "RESET_STREAM");
			retransmits.get_or_create().reset_stream.insert(id, reliable_size);
			frame.encode(buf);
			stats.reset_stream += 1;
		}

		// STOP_SENDING
		while buf.len() + frame::StopSending::SIZE_BOUND < max_size {
			let Some(frame) = pending.stop_sending.pop() else {
				break;
			};
			// Sent even once the final size is known, since the peer may still have arbitrarily
			// large amounts of data to (re)transmit. The stream holds its slot until this is
			// acknowledged, so `max_concurrent` bounds how many are owed.
			trace!(stream = %frame.id, "STOP_SENDING");
			frame.encode(buf);
			retransmits.get_or_create().stop_sending.push(frame);
			stats.stop_sending += 1;
		}

		// MAX_DATA
		if pending.max_data && buf.len() + 9 < max_size {
			pending.max_data = false;

			// `local_max_data` can grow bigger than `VarInt`.
			// For transmission inside QUIC frames we need to clamp it to the
			// maximum allowed `VarInt` size.
			let max = VarInt::try_from(self.local_max_data).unwrap_or(VarInt::MAX);

			trace!(value = max.into_inner(), "MAX_DATA");
			if max > self.sent_max_data {
				// Record that a `MAX_DATA` announcing a certain window was sent. This will
				// suppress enqueuing further `MAX_DATA` frames unless either the previous
				// transmission was not acknowledged or the window further increased.
				self.sent_max_data = max;
			}

			retransmits.get_or_create().max_data = true;
			buf.write(frame::FrameType::MAX_DATA);
			buf.write(max);
			stats.max_data += 1;
		}

		// MAX_STREAM_DATA
		while buf.len() + 17 < max_size {
			let Some(id) = pending.max_stream_data.pop_first() else {
				break;
			};
			let Some(rs) = self.recv.get_mut(&id).and_then(|s| s.as_deref_mut()) else {
				continue;
			};
			retransmits.get_or_create().max_stream_data.insert(id);

			let (max, _) = rs.max_stream_data(self.stream_receive_window);
			rs.record_sent_max_stream_data(max);

			trace!(stream = %id, max = max, "MAX_STREAM_DATA");
			buf.write(frame::FrameType::MAX_STREAM_DATA);
			buf.write(id);
			buf.write_var(max);
			stats.max_stream_data += 1;
		}

		// MAX_STREAMS
		for dir in Dir::iter() {
			if !pending.max_stream_id[dir as usize] || buf.len() + 9 >= max_size {
				continue;
			}

			pending.max_stream_id[dir as usize] = false;
			retransmits.get_or_create().max_stream_id[dir as usize] = true;
			self.sent_max_remote[dir as usize] = self.max_remote[dir as usize];
			trace!(value = self.max_remote[dir as usize], "MAX_STREAMS ({:?})", dir);
			buf.write(match dir {
				Dir::Uni => frame::FrameType::MAX_STREAMS_UNI,
				Dir::Bi => frame::FrameType::MAX_STREAMS_BIDI,
			});
			buf.write_var(self.max_remote[dir as usize]);
			match dir {
				Dir::Uni => stats.max_streams_uni += 1,
				Dir::Bi => stats.max_streams_bidi += 1,
			}
		}

		// STREAMS_BLOCKED
		for dir in Dir::iter() {
			if self.streams_blocked[dir as usize] {
				pending.streams_blocked[dir as usize] = true;
				self.streams_blocked[dir as usize] = false;
			}

			if !pending.streams_blocked[dir as usize] || buf.len() + 9 >= max_size {
				continue;
			}

			pending.streams_blocked[dir as usize] = false;
			retransmits.get_or_create().streams_blocked[dir as usize] = true;
			let limit = self.max[dir as usize];
			trace!(limit, "STREAMS_BLOCKED ({:?})", dir);
			buf.write(match dir {
				Dir::Uni => frame::FrameType::STREAMS_BLOCKED_UNI,
				Dir::Bi => frame::FrameType::STREAMS_BLOCKED_BIDI,
			});
			buf.write_var(limit);
			match dir {
				Dir::Uni => stats.streams_blocked_uni += 1,
				Dir::Bi => stats.streams_blocked_bidi += 1,
			}
		}

		// DATA_BLOCKED
		if pending.data_blocked && buf.len() + 9 < max_size {
			pending.data_blocked = false;
			// The peer may have raised the limit or a reset freed credit since queuing.
			if self.can_send_data_blocked() {
				retransmits.get_or_create().data_blocked = true;
				trace!(limit = self.max_data, "DATA_BLOCKED");
				buf.write(frame::FrameType::DATA_BLOCKED);
				buf.write_var(self.max_data);
				stats.data_blocked += 1;
			} else {
				// A writer may hit the same limit again after a reset.
				self.data_blocked_limit = None;
			}
		}

		// STREAM_DATA_BLOCKED
		while buf.len() + 17 < max_size {
			let Some(id) = pending.stream_data_blocked.pop_first() else {
				break;
			};
			let Some(limit) = self.stream_data_blocked_limit(id) else {
				continue;
			};
			retransmits.get_or_create().stream_data_blocked.insert(id);

			trace!(stream = %id, limit, "STREAM_DATA_BLOCKED");
			buf.write(frame::FrameType::STREAM_DATA_BLOCKED);
			buf.write(id);
			buf.write_var(limit);
			stats.stream_data_blocked += 1;
		}
		if pending.is_empty(self) {
			*pending = Retransmits::default();
		}
	}

	/// The frame bytes of the DATAGRAM [`Self::write_frames`] writes first, or `None` when it starts
	/// with a STREAM frame, which splits to fit, or has nothing to write
	pub(crate) fn next_datagram(&mut self) -> Option<usize> {
		self.pending.next_datagram()
	}

	/// Write STREAM and DATAGRAM frames in schedule order until the packet is full.
	///
	/// `payload` is the packet's frame space in `buf`, which may already hold control frames.
	/// A datagram cannot be split, so one too large for the room left ends the packet and
	/// leads the next one. One too large for even an empty packet, which a packet clamped
	/// below the path MTU can be, steps aside for what fits behind it instead, since
	/// [`Self::can_send_frames`] promised a frame and control frames alone would leave the
	/// packet short.
	///
	/// Each STREAM frame, which is retransmitted when lost, is recorded in `written`, the sent
	/// packet's own list, so no list is copied per packet. Returns how many DATAGRAM frames it
	/// wrote, which are not.
	pub(crate) fn write_frames(
		&mut self,
		buf: &mut impl FrameBuf,
		payload: Range<usize>,
		fair: bool,
		written: &mut StreamMetaVec,
	) -> u64 {
		let max_buf_size = payload.end;
		let mut datagrams = 0;
		let mut freed = false;
		while buf.len() + frame::Stream::SIZE_BOUND < max_buf_size {
			// Pop the next frame to send. A stream leaves the schedule once it has nothing
			// left to send, so a reset one stays only for data below its Reliable Size.
			let id = match self.pending.pop() {
				None => break,
				Some(Next::Stream(id)) => id,
				Some(Next::Datagram(group)) => {
					let (_, frame) = self.pending.datagram(group);
					if buf.len() + frame > max_buf_size {
						if payload.start + frame <= max_buf_size {
							break;
						}
						self.pending.defer_datagram(group);
						continue;
					}
					let datagram = self.pending.sent_datagram(group);
					trace!(len = datagram.len(), "DATAGRAM");
					datagram.encode(buf);
					datagrams += 1;
					continue;
				}
			};
			let stream = self
				.send
				.get_mut(&id)
				.and_then(|s| s.as_mut())
				.expect("scheduled stream is open");
			let start = buf.len();

			// Now that we know the `StreamId`, we can better account for how many bytes
			// are required to encode it.
			let max_buf_size = max_buf_size - buf.len() - 1 - VarInt::size(id.into());
			let lost = stream.pending.has_retransmits().then(|| stream.pending.buffered());
			let (offsets, encode_length) = stream.pending.poll_transmit(max_buf_size);
			if let Some(buffered) = lost {
				let released = buffered - stream.pending.buffered();
				self.buffered_data -= released;
				freed |= released > 0;
			}
			let fin = offsets.end == stream.pending.offset()
				&& match &mut stream.state {
					SendState::DataSent { fin_pending, .. } => {
						*fin_pending = false;
						true
					}
					SendState::Ready | SendState::ResetSent { .. } => false,
				};

			let meta = frame::StreamMeta { id, offsets, fin };
			trace!(id = %meta.id, off = meta.offsets.start, len = meta.offsets.end - meta.offsets.start, fin = meta.fin, "STREAM");
			meta.encode(encode_length, buf);

			for data in stream.pending.get(meta.offsets.clone()) {
				buf.put_slice(data);
			}

			// Requeue a stream with data left, possibly at an updated priority. With fairness,
			// it goes behind its equal-priority peers so they get a turn first. The frame's
			// bytes count against its group's share either way.
			let requeue = stream.is_pending().then_some(stream.priority);
			self.pending
				.sent(id, &mut stream.slot, buf.len() - start, requeue, fair);
			written.push(meta);
		}

		self.pending.restore();
		self.wake_room();
		if freed {
			// The lost ranges sent again no longer count toward the send window
			self.distribute();
		}
		datagrams
	}

	/// Whether STREAM `frame`, sent earlier, still has data a duplicate may carry
	pub(crate) fn can_duplicate(&self, frame: &frame::StreamMeta) -> bool {
		self.duplicable(frame.id)
			.is_some_and(|stream| stream.pending.unacked(frame.offsets.clone()))
	}

	/// Write STREAM frames resending what is still unacknowledged of `frames`, sent in an
	/// earlier packet, until the packet in `buf` is `max_buf_size` long, appending them to
	/// `written`
	///
	/// The duplicates are not queued for retransmission, and a reset stream's data expired, so
	/// it is never sent again.
	pub(crate) fn write_duplicates(
		&self,
		buf: &mut Vec<u8>,
		max_buf_size: usize,
		frames: &[frame::StreamMeta],
		written: &mut StreamMetaVec,
	) {
		for frame in frames {
			if buf.len() + frame::Stream::SIZE_BOUND >= max_buf_size {
				return;
			}
			let Some(stream) = self.duplicable(frame.id) else {
				continue;
			};
			let max_len = max_buf_size - buf.len() - 1 - VarInt::size(frame.id.into());
			let Some((offsets, encode_length)) = stream.pending.duplicate(frame.offsets.clone(), max_len) else {
				continue;
			};
			let meta = frame::StreamMeta {
				id: frame.id,
				fin: frame.fin && offsets.end == frame.offsets.end,
				offsets,
			};
			trace!(id = %meta.id, off = meta.offsets.start, len = meta.offsets.end - meta.offsets.start, fin = meta.fin, "STREAM (bandwidth probe)");
			meta.encode(encode_length, buf);
			for data in stream.pending.get(meta.offsets.clone()) {
				buf.put_slice(data);
			}
			written.push(meta);
		}
	}

	/// The send stream `id` if a duplicate of its data may still be sent: open, neither reset
	/// nor stopped by the peer
	fn duplicable(&self, id: StreamId) -> Option<&Send> {
		self.send
			.get(&id)?
			.as_deref()
			.filter(|stream| !stream.is_reset() && !stream.peer_stopped())
	}

	/// Process the acknowledgement of stream data
	///
	/// Returns the Reliable Size of a held reset to send now, once the peer holds all the data it
	/// waited on.
	pub(crate) fn received_ack_of(&mut self, frame: frame::StreamMeta, pending: &mut Retransmits) -> Option<u64> {
		let mut entry = match self.send.entry(frame.id) {
			hash_map::Entry::Vacant(_) => return None,
			hash_map::Entry::Occupied(e) => e,
		};

		let Some(stream) = entry.get_mut().as_mut() else {
			// Because we only call this after sending data on this stream,
			// this closure should be unreachable. If we did somehow screw that up,
			// then we might hit an underflow below with unpredictable effects down
			// the line. Best to short-circuit.
			return None;
		};

		let id = frame.id;
		let buffered = stream.pending.buffered();
		let was_pending = stream.is_pending();
		if let Some(observations) = &mut self.observations {
			observations.ack(&frame);
		}
		let finished = stream.ack(frame);
		// An ACK that splits the acknowledged ranges can hold more than it releases
		self.buffered_data = self.buffered_data - buffered + stream.pending.buffered();
		if was_pending && !stream.is_pending() {
			// A duplicate delivered the last of the data queued for retransmission
			self.pending.remove(&mut stream.slot);
		}
		let acked = stream.take_acked();
		if stream.pending.is_fully_acked() {
			// A quiesce waits for the data written before it to arrive.
			self.waits.wake_ended();
		}
		// The stream is unfinished or may still need retransmits
		let held = (!finished).then(|| stream.take_held_reset());
		// A reset is not reported as finished, like one without a Reliable Size
		let reset = stream.is_reset();
		let freed = match held {
			None => {
				pending.drop_reset(id);
				entry.remove()
			}
			Some(_) => None,
		};
		if acked {
			self.waits.wake(id, Wait::Acked);
		}
		// One ACK frame acknowledges many STREAM frames: the credit they free passes on once, at
		// `Self::end_ack_batch`
		self.credit_freed = true;
		if let Some(held) = held {
			return held;
		}

		if let Some(stream) = freed {
			self.send_freed(id, stream);
		}
		self.stream_freed(id, StreamHalf::Send);
		if !reset {
			self.waits.wake(id, Wait::End);
		}
		None
	}

	/// Queue `frame`'s data to send again, returning whether its stream now has data to send
	pub(crate) fn retransmit(&mut self, frame: frame::StreamMeta) -> bool {
		let Some(stream) = self.send.get_mut(&frame.id).and_then(|s| s.as_mut()) else {
			// Loss of data on a closed stream is a noop
			return false;
		};
		let was_pending = stream.is_pending();
		// The Reliable Size of a reset stream supersedes any FIN
		if frame.fin
			&& let SendState::DataSent { fin_pending, .. } = &mut stream.state
		{
			*fin_pending = true;
		}
		let buffered = stream.pending.buffered();
		stream.pending.retransmit(frame.offsets);
		let now_buffered = stream.pending.buffered();
		self.buffered_data = self.buffered_data - buffered + now_buffered;
		let pending = stream.is_pending();
		if !was_pending && pending {
			self.pending.push(frame.id, &mut stream.slot, stream.priority);
		}
		if now_buffered < buffered {
			// A loss that joins two lost ranges holds less, and no ACK may follow to pass that on
			self.distribute();
		}
		pending
	}

	pub(crate) fn received_max_streams(&mut self, dir: Dir, count: u64) -> Result<(), TransportError> {
		if count > MAX_STREAM_COUNT {
			return Err(TransportError::FRAME_ENCODING_ERROR("unrepresentable stream limit"));
		}

		let current = &mut self.max[dir as usize];
		if count > *current {
			*current = count;
			self.streams_blocked[dir as usize] = false;
			self.open_refused[dir as usize] = false;
			self.waits.wake_open(dir);
		}

		Ok(())
	}

	/// Handle increase to connection-level flow control limit
	pub(crate) fn received_max_data(&mut self, n: VarInt) {
		self.max_data = self.max_data.max(n.into());
		self.distribute();
	}

	pub(crate) fn received_max_stream_data(
		&mut self,
		id: StreamId,
		offset: u64,
		pending: &mut Retransmits,
	) -> Result<(), TransportError> {
		self.validate_send_id(id).inspect_err(|_| {
			debug!("received illegal MAX_STREAM_DATA frame");
		})?;

		self.insert_remote(id);

		let max_send_data = self.max_send_data(id);
		if let Some(ss_opt) = self.send.get_mut(&id) {
			let ss = ss_opt.get_or_insert_with(|| Send::new(max_send_data));
			if ss.increase_max_data(offset) {
				pending.drop_stream_data_blocked(id);
				self.send_unblocked(id);
			}
		}

		Ok(())
	}

	/// Wake the writer of a stream whose flow control limit just rose past what it has written,
	/// once it is its turn for connection credit
	fn send_unblocked(&mut self, id: StreamId) {
		let stream = self.send.get_mut(&id).and_then(|s| s.as_mut()).unwrap();
		if !stream.is_writable() || stream.peer_stopped() {
			return;
		}
		let rank = stream.rank(&self.pending);
		// What it tried to write is unknown, but the new stream credit bounds it.
		let demand = stream.max_data - stream.offset();
		if self.waits.is_waiting(id, Wait::Write) {
			self.admission.wait(id, &mut stream.blocked, rank, demand, None);
		}
		self.distribute();
	}

	/// Packetizing newly queued bytes changes neither the local send window nor writer
	/// reservations, and retransmitting only frees some of it.
	/// Settle grants and sample fullness once for all paths before building packets.
	#[inline]
	pub(crate) fn prepare_transmit(&mut self, now: Instant, closed: bool) -> bool {
		if self.admission.is_idle() {
			return self.buffered_data >= self.send_window;
		}
		self.prepare_busy_transmit(now, closed)
	}

	#[cold]
	#[inline(never)]
	fn prepare_busy_transmit(&mut self, now: Instant, closed: bool) -> bool {
		self.settle_busy_grants(now, closed);
		self.send_window_full()
	}

	/// Whether the local send buffer prevents the application from writing more data.
	#[inline]
	pub(crate) fn send_window_full(&mut self) -> bool {
		self.buffered_data >= self.send_window || self.headroom_blocked()
	}

	fn headroom_blocked(&mut self) -> bool {
		let room = self.window_room().saturating_sub(self.admission.granted());
		let base = self.headroom_base();
		if base == 0 || room > admission::Rank::max_headroom(base) {
			return false;
		}
		// The driver may transmit again after an ACK before the woken writer runs.
		let capped = |pending: &mut Schedule<StreamId, frame::OutgoingDatagram>, rank: admission::Rank| {
			let headroom = rank.headroom(base, |p, cap| pending.levels_above(p, cap));
			headroom > 0 && room <= headroom
		};
		self.admission
			.lowest_waiting(|id| self.waits.is_waiting(id, Wait::Write))
			.is_some_and(|rank| capped(&mut self.pending, rank))
			|| self.admission.grantees().any(|id| {
				let stream = self.send[&id].as_ref().expect("a grant has a stream");
				let rank = stream.rank(&self.pending);
				capped(&mut self.pending, rank)
			})
	}

	/// Returns the maximum amount of data this is allowed to be written on the connection
	pub(crate) fn write_limit(&self) -> u64 {
		(self.max_data - self.data_sent)
			// `send_window` can be set after construction to something *less* than `buffered_data`
			.min(self.send_window.saturating_sub(self.buffered_data))
	}

	/// Only transmit and timeout drives have a fresh clock. A datagram may have waited in the
	/// endpoint queue longer than the entire scheduling allowance before it woke the writer.
	pub(crate) fn settle_grants(&mut self, now: Instant, closed: bool) {
		if !self.admission.is_idle() {
			self.settle_busy_grants(now, closed);
		}
	}

	fn settle_busy_grants(&mut self, now: Instant, closed: bool) {
		if !closed && self.admission.settle(now) {
			self.distribute();
			// Credit handed on by expiry gets a full turn of its own.
			self.admission.settle(now);
		}
	}

	/// A dead grant can be the only thing holding up a connection with no more packets due.
	pub(crate) fn grant_deadline(&self) -> Option<Instant> {
		self.admission.deadline()
	}

	/// End a batch of acknowledgements, such as one ACK frame's: one credit event however many
	/// STREAM frames it acknowledged, granting what they freed at once, top-down
	pub(crate) fn end_ack_batch(&mut self) {
		if std::mem::take(&mut self.credit_freed) {
			self.distribute();
		}
	}

	/// Application calls can create a grant outside the driver, even without queuing a transmit.
	pub(super) fn pass_credit(&mut self) {
		if self.admission.is_empty() {
			return;
		}
		let armed = self.grant_deadline().is_some();
		self.grant_waiting();
		if !armed && self.grant_deadline().is_some() {
			self.waits.wake_timer();
		}
	}

	/// Grant the credit nobody holds to the waiting writers, highest rank first, waking each
	#[inline]
	fn distribute(&mut self) {
		if !self.admission.is_empty() {
			self.grant_waiting();
		}
	}

	/// [`Self::distribute`] once a writer waits
	///
	/// Stops at the first writer the headroom above it leaves nothing, since every writer behind
	/// it keeps at least as much.
	fn grant_waiting(&mut self) {
		let base = self.headroom_base();
		loop {
			let granted = self.admission.granted();
			let free = self.write_limit().saturating_sub(granted);
			let Some((rank, id)) = self.admission.top().filter(|_| free > 0) else {
				return;
			};
			let window = self.window_room().saturating_sub(granted);
			let headroom = rank.headroom(base, |p, cap| self.pending.levels_above(p, cap));
			let allowed = free.min(window.saturating_sub(headroom));
			if allowed == 0 {
				return;
			}
			// A waiting writer's state is allocated, and freeing it ends the wait.
			let stream = self
				.send
				.get_mut(&id)
				.and_then(|s| s.as_mut())
				.expect("a waiting writer's stream");
			// If it's no longer sensible to write to a stream (even to detect an error) then don't
			// report it. A writer nobody polls for any more waits again on its next poll, unless
			// it was woken for a grant it has yet to take.
			if stream.is_writable()
				&& !stream.peer_stopped()
				&& stream.max_data > stream.offset()
				&& (self.waits.is_waiting(id, Wait::Write) || self.admission.holds_grant(id))
			{
				self.admission.grant_top(id, &mut stream.blocked, allowed);
				self.waits.wake(id, Wait::Write);
			} else {
				self.admission.remove(id, &mut stream.blocked);
			}
		}
	}

	/// What of `room` the writer of `id` may take for `demand` bytes, when the write path's
	/// usual case does not settle it
	///
	/// A writer granted credit keeps only what this write can take of it, and passes the rest on
	/// now, so a write that fits leaves nothing of its grant to pass on after it.
	pub(super) fn admit(&mut self, id: StreamId, room: u64, demand: u64) -> admission::Admitted {
		let window = self.window_room();
		let Some(stream) = self.send.get(&id).and_then(|s| s.as_deref()) else {
			// Its state is not allocated yet, so it is ungrouped and neither waits nor holds a grant
			let free = room.saturating_sub(self.admission.granted());
			return admission::Admitted {
				own: 0,
				limit: free,
				prior_turn: None,
			};
		};
		let need = demand.min(stream.max_data - stream.offset());
		let rank = stream.rank(&self.pending);
		let stream = self.send.get_mut(&id).and_then(|s| s.as_mut()).expect("checked above");
		// The poll ends its wait first, so the grant it trims passes to the writers behind it
		let prior_turn = self.admission.end_wait(id, &mut stream.blocked);
		if self.admission.trim(id, need) {
			self.pass_credit();
		}
		let base = self.headroom_base();
		let stream = self.send.get_mut(&id).and_then(|s| s.as_mut()).expect("checked above");
		let pending = &mut self.pending;
		let admitted = self.admission.admit(
			id,
			&mut stream.blocked,
			admission::Room { total: room, window },
			demand,
			admission::Rank::max_headroom(base),
			|| rank.headroom(base, |priority, cap| pending.levels_above(priority, cap)),
		);
		admission::Admitted { prior_turn, ..admitted }
	}

	/// Move the waiting writer of `id` to its rank after its priority or group changed, off the
	/// usual path of a stream nobody waits on
	#[cold]
	#[inline(never)]
	pub(super) fn rerank(&mut self, id: StreamId) {
		if let Some(Some(stream)) = self.send.get(&id) {
			self.admission.rerank(id, stream.rank(&self.pending));
		}
	}

	/// Move a send group to `priority`, its waiting writers with it
	pub(super) fn set_group_priority(&mut self, group: usize, priority: i64) {
		let old = self.pending.group_priority(group);
		if old == priority {
			return;
		}
		self.pending.set_group_priority(group, priority);
		self.admission.set_group_priority(group, priority);
		self.pass_credit();
	}

	/// The headroom base for this connection's send window.
	pub(super) fn headroom_base(&self) -> u64 {
		admission::headroom_base(self.send_window)
	}

	/// What the send window has room for, which is all the headroom applies to.
	fn window_room(&self) -> u64 {
		// `send_window` can be set after construction to something *less* than `buffered_data`
		self.send_window.saturating_sub(self.buffered_data)
	}

	/// Queues MAX_STREAM_ID frames in `pending` if needed
	///
	/// Returns whether any frames were queued.
	pub(crate) fn queue_max_stream_id(&mut self, pending: &mut Retransmits) -> bool {
		let mut queued = false;
		for dir in Dir::iter() {
			let diff = self.max_remote[dir as usize] - self.sent_max_remote[dir as usize];
			// Batch updates while the peer still has advertised credit. Long-lived streams can
			// hold most of the window, so waiting for a batch after it is spent would deadlock.
			if diff > 0
				&& (diff > self.max_concurrent[dir as usize] / 8
					|| self.next_remote[dir as usize] >= self.sent_max_remote[dir as usize])
			{
				pending.max_stream_id[dir as usize] = true;
				queued = true;
			}
		}
		queued
	}

	/// Check for errors entailed by the peer's use of `id` as a send stream
	pub(crate) fn validate_receive_id(&self, id: StreamId) -> Result<(), TransportError> {
		if self.side == id.initiator() {
			match id.dir() {
				Dir::Uni => {
					return Err(TransportError::STREAM_STATE_ERROR(
						"illegal operation on send-only stream",
					));
				}
				Dir::Bi if id.index() >= self.next[Dir::Bi as usize] => {
					return Err(TransportError::STREAM_STATE_ERROR("operation on unopened stream"));
				}
				Dir::Bi => {}
			};
		} else {
			// A raised `max_remote` may not be in a `MAX_STREAMS` frame yet
			let limit = self.sent_max_remote[id.dir() as usize];
			if id.index() >= limit {
				return Err(TransportError::STREAM_LIMIT_ERROR(""));
			}
		}
		Ok(())
	}

	/// Check for errors entailed by the peer's use of `id` as a receive stream
	fn validate_send_id(&self, id: StreamId) -> Result<(), TransportError> {
		if self.side == id.initiator() {
			if self.is_local_unopened(id) {
				return Err(TransportError::STREAM_STATE_ERROR("operation on unopened stream"));
			}
		} else {
			// A raised `max_remote` may not be in a `MAX_STREAMS` frame yet
			let limit = self.sent_max_remote[id.dir() as usize];
			if id.index() >= limit {
				return Err(TransportError::STREAM_LIMIT_ERROR(""));
			}
			if id.dir() == Dir::Uni {
				return Err(TransportError::STREAM_STATE_ERROR("operation on recv-only stream"));
			}
		}
		Ok(())
	}

	/// Whether a locally initiated stream has never been open
	pub(crate) fn is_local_unopened(&self, id: StreamId) -> bool {
		id.index() >= self.next[id.dir() as usize]
	}

	pub(crate) fn set_max_concurrent(&mut self, dir: Dir, count: VarInt) {
		let full = self.local_full(dir);
		self.max_concurrent[dir as usize] = count.into();
		self.ensure_remote_streams(dir);
		if full && !self.local_full(dir) {
			self.waits.wake_open(dir);
		}
	}

	/// See [`Limits::max_local_streams`](crate::Limits::max_local_streams)
	pub(crate) fn set_max_local(&mut self, count: NonZeroU64) {
		let full = [Dir::Bi, Dir::Uni].map(|dir| (dir, self.local_full(dir)));
		self.max_local = Some(count);
		for (dir, full) in full {
			if full && !self.local_full(dir) {
				self.waits.wake_open(dir);
			}
		}
	}

	/// Whether the streams opened here use up our own limit
	pub(super) fn local_full(&self, dir: Dir) -> bool {
		let max = self
			.max_local
			.map_or(self.max_concurrent[dir as usize], NonZeroU64::get);
		self.local_open[dir as usize] >= max
	}

	#[cfg(test)]
	pub(crate) fn max_concurrent(&self, dir: Dir) -> u64 {
		self.allocated_remote_count[dir as usize]
	}

	pub(crate) fn set_send_window(&mut self, send_window: u64) {
		self.send_window = send_window;
		self.pass_credit();
	}

	/// The connection receive window now in force.
	pub(crate) fn receive_window(&self) -> u64 {
		self.receive_window
	}

	/// The most credit one receive stream may hold: the largest window ever in force, since
	/// credit already granted outlives a shrink.
	pub(crate) fn peak_stream_receive_window(&self) -> u64 {
		self.peak_stream_receive_window
	}

	/// Set the receive window of each stream, which applies as each stream's credit is next
	/// extended: credit already granted cannot be taken back.
	pub(crate) fn set_stream_receive_window(&mut self, window: u64) {
		self.stream_receive_window = window;
		self.peak_stream_receive_window = self.peak_stream_receive_window.max(window);
	}

	#[cfg(test)]
	pub(super) fn shrink_debt(&self) -> u64 {
		self.receive_window_shrink_debt
	}

	/// Set the receive_window, returning whether a `MAX_DATA` is due.
	///
	/// A shrink leaves the stuck verdict alone, since it changes neither the advertised limit nor
	/// what arrived, but it lowers the batch a `MAX_DATA` waits for, and fails the leases waiting
	/// for more than the window now holds.
	pub(crate) fn set_receive_window(&mut self, receive_window: VarInt) -> bool {
		let receive_window = receive_window.into();
		if receive_window >= self.receive_window {
			// Growth first cancels what an earlier shrink still owes, so it is credited once.
			let growth: u64 = receive_window - self.receive_window;
			let cancelled = growth.min(self.receive_window_shrink_debt);
			self.receive_window_shrink_debt -= cancelled;
			self.window_max_data = self.window_max_data.saturating_add(growth - cancelled);
			self.receive_window = receive_window;
			return self.grant();
		}
		let diff = self.receive_window - receive_window;
		self.receive_window_shrink_debt = self.receive_window_shrink_debt.saturating_add(diff);
		self.receive_window = receive_window;
		self.wake_too_large();
		self.max_data_due()
	}

	/// Allocate state for a locally-initiated stream
	pub(super) fn insert_local(&mut self, id: StreamId) {
		debug_assert_eq!(id.initiator(), self.side);
		assert!(self.send.insert(id, None).is_none());
		if id.dir() == Dir::Bi {
			assert!(self.recv.insert(id, None).is_none());
		}
	}

	/// Open remotely-initiated streams up to and including `id`, and make `id` a slot
	///
	/// A frame for index N implicitly opens `0..N`, which stay slotless until [`Self::materialize`].
	fn insert_remote(&mut self, id: StreamId) {
		let dir_idx = id.dir() as usize;
		let index = id.index();

		if id.initiator() == self.side || index >= self.max_remote[dir_idx] {
			return;
		}

		let next = self.next_remote[dir_idx];
		if index < next {
			self.materialize(id);
			return;
		}

		if index > next {
			self.skipped[dir_idx].insert(next..index);
		}
		self.insert_slots(id);
		self.next_remote[dir_idx] = index + 1;
		self.waits.wake_accept(id.dir());
	}

	/// Give a stream the peer opened implicitly its slots, if it has none yet
	pub(super) fn materialize(&mut self, id: StreamId) {
		if self.skipped[id.dir() as usize].remove(id.index()..id.index() + 1) {
			self.insert_slots(id);
		}
	}

	fn insert_slots(&mut self, id: StreamId) {
		assert!(self.recv.insert(id, None).is_none());
		if id.dir() == Dir::Bi {
			assert!(self.send.insert(id, None).is_none());
		}
	}

	/// Adds credits to the connection flow control window
	///
	/// Returns whether a `MAX_DATA` frame should be enqueued as soon as possible.
	/// This will only be the case if the window update would is significant
	/// enough. As soon as a window update with a `MAX_DATA` frame has been
	/// queued, the [`Recv::record_sent_max_stream_data`] function should be called to
	/// suppress sending further updates until the window increases significantly
	/// again.
	pub(super) fn add_read_credits(&mut self, credits: u64) -> bool {
		if credits > self.receive_window_shrink_debt {
			let net_credits = credits - self.receive_window_shrink_debt;
			self.window_max_data = self.window_max_data.saturating_add(net_credits);
			self.receive_window_shrink_debt = 0;
		} else {
			self.receive_window_shrink_debt -= credits;
		}

		self.grant();
		self.max_data_due()
	}

	/// Raise `local_max_data` as far as the window and any rate cap allow, returning whether
	/// it rose.
	///
	/// A cap grants only what its bucket holds, counting the credit still outstanding, so the
	/// peer never holds more unspent credit than one burst. It grants in steps of
	/// [`rate_step`](Self::rate_step), or whatever the window has room for, so a peer kept at
	/// its limit is not answered with a grant of a few bytes per packet.
	fn grant(&mut self) -> bool {
		let limit = match &self.receive_rate {
			None => self.window_max_data,
			Some(bucket) => {
				let limit = self
					.window_max_data
					.min(self.data_recvd.saturating_add(bucket.available()));
				let step = rate_step(bucket).min(self.window_max_data - self.local_max_data);
				match limit >= self.local_max_data.saturating_add(step) {
					true => limit,
					false => self.local_max_data,
				}
			}
		};
		let raised = limit > self.local_max_data;
		self.local_max_data = self.local_max_data.max(limit);
		raised
	}

	/// Cap what the peer sends, or lift the cap, returning whether a `MAX_DATA` frame is due.
	///
	/// A new cap starts with a full burst, which counts the credit already outstanding.
	pub(crate) fn set_receive_rate(&mut self, rate: Rate) -> bool {
		match (rate, &mut self.receive_rate) {
			(Rate::Unlimited, bucket) => *bucket = None,
			(Rate::BytesPerSecond(rate), Some(bucket)) => bucket.set_rate(rate),
			(Rate::BytesPerSecond(rate), bucket @ None) => *bucket = Some(Bucket::new(rate)),
		}
		self.grant();
		self.max_data_due()
	}

	/// Earn the rate cap's credit up to `now`.
	fn refill_receive_rate(&mut self, now: Instant) {
		if let Some(bucket) = &mut self.receive_rate {
			bucket.refill(now);
		}
	}

	/// Charge a received datagram's payload to the rate cap, returning whether it fits.
	///
	/// A datagram the cap has no room for is dropped, the same as one lost in the network.
	/// It is not refused for the credit outstanding, so unspent stream credit never starves
	/// datagrams; the stream bytes that spend that credit later overdraw the bucket instead,
	/// which withholds the next grant.
	pub(crate) fn admit_datagram(&mut self, len: usize) -> bool {
		let Some(bucket) = &mut self.receive_rate else {
			return true;
		};
		if bucket.available() < len as u64 {
			return false;
		}
		bucket.charge(len as u64);
		true
	}

	/// When the rate cap next earns enough beyond the peer's unspent credit to be worth a grant.
	///
	/// Set whether or not the window has room, so a reader releasing memory later finds the
	/// credit already earned and grants it on the spot: a release alone may not wake the
	/// connection to ask again.
	pub(crate) fn receive_rate_deadline(&self) -> Option<Instant> {
		let bucket = self.receive_rate.as_ref()?;
		let outstanding = self.local_max_data - self.data_recvd;
		let want = outstanding.saturating_add(rate_step(bucket)).min(bucket.burst());
		if want <= outstanding {
			// The peer already holds a burst of unspent credit.
			return None;
		}
		bucket.ready_at(want)
	}

	/// Grant the rate cap's credit earned by `now`, returning whether a `MAX_DATA` frame is due.
	pub(crate) fn grant_receive_rate(&mut self, now: Instant) -> bool {
		self.refill_receive_rate(now);
		self.grant();
		self.max_data_due()
	}

	/// Whether the window has grown enough since the last `MAX_DATA` to be worth announcing.
	///
	/// Updates are batched to a fraction of the receive window, which accommodates bigger windows
	/// with fewer frames. Once the peer is within that fraction of its limit any increase is
	/// worth a frame, because the credit an application holds may never add up to the fraction.
	fn max_data_due(&self) -> bool {
		if self.local_max_data > VarInt::MAX.into_inner() {
			return false;
		}

		let sent = self.sent_max_data.into_inner();
		// A cap grants a burst at most, so batch to that.
		let window = match &self.receive_rate {
			Some(bucket) => self.receive_window.min(bucket.burst()),
			None => self.receive_window,
		};
		let threshold = window / 8;
		let diff = self.local_max_data - sent;
		// A cap under eight bytes a second batches to nothing, so require new credit first.
		diff > 0 && (diff >= threshold || sent.saturating_sub(self.data_recvd) < threshold)
	}

	/// Whether the peer accepts RESET_STREAM_AT, so a reset still delivers its reliable prefix
	pub(crate) fn peer_reset_stream_at(&self) -> bool {
		self.peer_reset_stream_at
	}

	pub(crate) fn credit_stats(&self) -> CreditStats {
		CreditStats {
			leased: self.held,
			available: self.local_max_data.saturating_sub(self.data_recvd),
			evicted: self.evicted,
			peak_spent: self.peak_spent,
			held: self.holds.stats,
		}
	}

	/// Drop a send stream's state, keeping how it ended until the application releases its ID
	fn send_freed(&mut self, id: StreamId, mut stream: Box<Send>) {
		if let Some(observations) = &mut self.observations {
			observations.remove(id);
		}
		self.pending.leave(&mut stream.slot);
		// Its grant, and room its group's level kept as headroom, pass on at the end of the ACK
		// batch that freed it
		self.admission.remove(id, &mut stream.blocked);
		self.credit_freed = true;
		if !stream.released
			&& let Some(end) = stream.end()
		{
			self.ends.insert(id, (end, stream.acked_len(), stream.sent_len()));
		}
	}

	/// The state of send stream `id`, allocated on first use
	///
	/// A free function over the map, so the caller can still reach the other fields.
	pub(super) fn send_mut(
		send: &mut FxHashMap<StreamId, Option<Box<Send>>>,
		id: StreamId,
		max_data: VarInt,
	) -> Result<&mut Send, Error> {
		let stream = send
			.get_mut(&id)
			.ok_or(Error::Closed)?
			.get_or_insert_with(|| Send::new(max_data));
		match stream.released {
			true => Err(Error::Closed),
			false => Ok(stream),
		}
	}

	/// Update counters for removal of a stream
	pub(super) fn stream_freed(&mut self, id: StreamId, half: StreamHalf) {
		let fully_free = id.dir() == Dir::Uni
			|| match half {
				StreamHalf::Send => !self.recv.contains_key(&id),
				StreamHalf::Recv => !self.send.contains_key(&id),
			};
		if fully_free && id.initiator() != self.side {
			self.allocated_remote_count[id.dir() as usize] -= 1;
			self.ensure_remote_streams(id.dir());
		} else if fully_free {
			let full = self.local_full(id.dir());
			self.local_open[id.dir() as usize] -= 1;
			if full && !self.local_full(id.dir()) {
				self.waits.wake_open(id.dir());
			}
		}
		self.waits.wake_ended();
		if half == StreamHalf::Send {
			self.send_streams -= 1;
			if self.send.capacity() > self.send.len().saturating_mul(4) {
				self.send.shrink_to_fit();
			}
			self.admission.shrink();
		} else {
			// Contract geometrically, so a surviving stream cannot pin a burst's empty slots and
			// removing a burst costs linear work overall. Empty tables release every slot.
			if self.recv.capacity() > self.recv.len().saturating_mul(4) {
				self.recv.shrink_to_fit();
			}
		}
		self.waits.freed(id);
	}

	/// Free the receive half and return all connection credit its lease still holds.
	///
	/// Neither the application nor the peer's final size needs `recv` any more, but one that
	/// still owes a STOP_SENDING stays, stopped, until [`Self::stop_sending_acked`].
	///
	/// Nothing is recycled: a recycled `Recv` and its chunk index would stay allocated per peak
	/// concurrent stream for the connection's lifetime, and reusing one saved only 0.1 to 0.3% of
	/// the instructions a burst costs (`benches/receive_bursts.rs`).
	///
	/// Returns whether a `MAX_DATA` frame should be enqueued for that credit.
	pub(super) fn stream_recv_freed(&mut self, id: StreamId, mut recv: Box<Recv>) -> bool {
		let evicted = recv.reader.is_evicted();
		let transmit = self.discard_lease(id, &mut recv.lease, evicted);
		self.unlooked.remove(&id);
		if self.unlooked.capacity() > self.unlooked.len().saturating_mul(4) {
			self.unlooked.shrink_to_fit();
		}
		if recv.asked == Asked::Owed {
			self.hold_stopped(id, recv);
		} else {
			self.stream_freed(id, StreamHalf::Recv);
		}
		transmit
	}

	/// Keep a receive half that is done but for its unacknowledged STOP_SENDING, and so its slot,
	/// failing the application's calls as if it were gone
	#[cold]
	#[inline(never)]
	fn hold_stopped(&mut self, id: StreamId, mut recv: Box<Recv>) {
		recv.reader = Reader::Stopped;
		recv.assembler.clear();
		self.recv.insert(id, Some(recv));
		self.waits.wake(id, Wait::Read);
		self.waits.wake_ended();
	}

	/// Free every receive half, accepted or not, without the per-stream work of a stop: the
	/// connection is closed, so neither the peer nor a reader hears of any
	#[cfg(feature = "_quiesce")]
	pub(crate) fn discard_unread(&mut self, pending: &mut Retransmits) {
		pending.stop_sending = Vec::new();
		pending.max_stream_data = BTreeSet::new();
		self.recv = FxHashMap::default();
		self.unlooked = FxHashSet::default();
		self.ranks = BTreeSet::new();
		self.skipped = Default::default();
		self.next_reported_remote = self.next_remote;
		(self.held, self.evicted_held) = (0, 0);
	}

	pub(super) fn max_send_data(&self, id: StreamId) -> VarInt {
		let remote = self.side != id.initiator();
		match id.dir() {
			Dir::Uni => self.initial_max_stream_data_uni,
			// Remote/local appear reversed here because the transport parameters are named from
			// the perspective of the peer.
			Dir::Bi if remote => self.initial_max_stream_data_bidi_local,
			Dir::Bi => self.initial_max_stream_data_bidi_remote,
		}
	}
}

/// The least a rate cap grants at once: an eighth of its burst, as the window batches its own
/// grants to an eighth of itself.
fn rate_step(bucket: &Bucket) -> u64 {
	(bucket.burst() / 8).max(1)
}

#[cfg(test)]
mod eviction_tests {
	use super::*;
	use crate::connection::streams::recv;
	use bytes::Bytes;
	use std::task::Poll;

	fn data(client: &mut StreamsState, id: StreamId, offset: u64, len: usize, fin: bool) {
		let _ = client
			.received(
				frame::Stream {
					id,
					offset,
					fin,
					data: Bytes::from(vec![0; len]),
				},
				&mut Retransmits::default(),
			)
			.unwrap();
	}

	fn wait(client: &mut StreamsState, id: StreamId, want: usize) -> Poll<Result<(), recv::Error>> {
		let mut pending = Retransmits::default();
		let result = recv::Stream {
			id,
			state: client,
			pending: &mut pending,
		}
		.peek(want);
		client.check_leases();
		result.0
	}

	fn stop(client: &mut StreamsState, id: StreamId, code: u32) {
		let mut pending = Retransmits::default();
		let _ = recv::Stream {
			id,
			state: client,
			pending: &mut pending,
		}
		.stop(code.into());
		client.check_leases();
	}

	fn stuck(window: u64) -> (StreamsState, [StreamId; 2]) {
		let client = StreamsState::new(
			Side::Client,
			128u32.into(),
			128u32.into(),
			1024 * 1024,
			VarInt::from_u64(2 * window).unwrap(),
			VarInt::from_u64(2 * window).unwrap(),
		);
		let ids = [0, 1].map(|index| StreamId::new(Side::Server, Dir::Uni, index));
		(client, ids)
	}

	#[test]
	fn stuck_check_stays_linear() {
		const STREAMS: u64 = 512;
		let mut client = StreamsState::new(
			Side::Client,
			1024u32.into(),
			1024u32.into(),
			1024 * 1024,
			VarInt::from_u64(STREAMS).unwrap(),
			VarInt::from_u64(STREAMS).unwrap(),
		);
		let ids: Vec<_> = (0..STREAMS)
			.map(|index| StreamId::new(Side::Server, Dir::Uni, index))
			.collect();
		for &id in &ids {
			data(&mut client, id, 0, 1, false);
		}
		for &id in &ids {
			assert!(matches!(wait(&mut client, id, 2), Poll::Pending));
		}
		assert_eq!(client.credit_stats().evicted, 1);
		assert!(
			client.scans <= 4 * STREAMS as usize,
			"{} streams looked at for {STREAMS} waits",
			client.scans
		);
	}

	#[test]
	fn creditless_arrivals_skip_the_stuck_check() {
		const WINDOW: u64 = 1000;
		let (mut client, ids) = stuck(WINDOW);
		data(&mut client, ids[1], 0, 10, false);
		stop(&mut client, ids[1], 0);
		let room = client.local_max_data - client.data_recvd;
		data(&mut client, ids[0], 0, room as usize, false);
		assert_eq!(client.local_max_data, client.data_recvd, "the peer is at its limit");

		let scans = client.scans;
		for _ in 0..100 {
			data(&mut client, ids[0], 0, 10, false);
			data(&mut client, ids[1], 0, 10, false);
		}
		assert_eq!(client.scans, scans);
	}

	#[test]
	fn repeated_evictions_stay_cheap() {
		const STREAMS: u64 = 512;
		const CYCLES: u64 = 64;
		let mut client = StreamsState::new(
			Side::Client,
			4096u32.into(),
			4096u32.into(),
			1024 * 1024,
			VarInt::from_u64(STREAMS).unwrap(),
			VarInt::from_u64(STREAMS).unwrap(),
		);
		for index in 0..STREAMS + CYCLES {
			let id = StreamId::new(Side::Server, Dir::Uni, index);
			data(&mut client, id, 0, 1, false);
			assert!(matches!(wait(&mut client, id, 2), Poll::Pending));
			if index == STREAMS - 1 {
				client.scans = 0;
			}
		}
		assert_eq!(client.credit_stats().evicted, 1 + CYCLES);
		assert!(
			client.scans <= 4 * CYCLES as usize,
			"{} entries looked at for {CYCLES} evictions among {STREAMS} streams",
			client.scans
		);
	}
}

#[inline]
pub(super) fn get_or_insert_recv<'a>(
	opt: &'a mut Option<Box<Recv>>,
	initial_window: &[u64; 2],
	id: StreamId,
) -> &'a mut Recv {
	opt.get_or_insert_with(|| Recv::new(initial_window[id.dir() as usize]))
}

#[cfg(test)]
mod benchmark {
	use super::*;
	use crate::connection::streams::recv;
	use bytes::{Buf, Bytes};

	/// Ingest and release whole leases across many streams.
	/// The lease cost must stay flat as the stream count grows.
	#[test]
	#[ignore = "release benchmark, run by nightly"]
	#[expect(
		clippy::disallowed_methods,
		clippy::disallowed_types,
		reason = "the benchmark measures real receive cost"
	)]
	fn benchmark_receive_credit() {
		const BYTES: usize = 1 << 30;
		println!("streams,payload,lease_ns_per_read");
		for streams in [1u64, 64, 4096] {
			for payload in [1200usize, 64 * 1024] {
				let rounds = (BYTES / payload / streams as usize).max(1) as u64;
				let chunk = Bytes::from(vec![0; payload]);

				let mut client = StreamsState::new(
					Side::Client,
					VarInt::from_u64(streams).unwrap(),
					0u32.into(),
					0,
					VarInt::from_u64(1 << 50).unwrap(),
					VarInt::from_u64(1 << 40).unwrap(),
				);
				let mut pending = Retransmits::default();
				let start = std::time::Instant::now();
				for round in 0..rounds {
					for index in 0..streams {
						let id = StreamId::new(Side::Server, Dir::Uni, index);
						let frame = frame::Stream {
							id,
							offset: round * payload as u64,
							fin: false,
							data: chunk.clone(),
						};
						let _ = client.received(frame, &mut Retransmits::default()).unwrap();
						let mut recv = recv::Stream {
							id,
							state: &mut client,
							pending: &mut pending,
						};

						let mut lease = recv.lease(1).unwrap();
						std::hint::black_box(lease.copy_to_bytes(lease.remaining()));
						recv.release(lease);
					}
				}
				let ns = start.elapsed().as_nanos() as f64 / (rounds * streams) as f64;
				println!("{streams},{payload},{ns:.1}");
			}
		}
	}
}
