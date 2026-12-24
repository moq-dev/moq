use std::{
	collections::{BTreeSet, hash_map},
	convert::TryFrom,
	mem,
	ops::Range,
};

use bytes::BufMut;
use rustc_hash::{FxHashMap, FxHashSet};
use tracing::{debug, trace};

use super::{
	Asked, Next, Reader, Recv, Retransmits, Schedule, Send, SendState, StreamHalf, ThinRetransmits,
	admission::{self, Admission},
	lease::Rank,
	schedule::Late,
	send::{self, End, Error, Stop},
};
use crate::{
	Dir, Duration, Instant, MAX_STREAM_COUNT, Rate, Side, StreamId, TransportError, VarInt,
	coding::{BufMutExt, FrameBuf},
	connection::ConnectionTag,
	connection::rate::Bucket,
	connection::stats::{CreditStats, DeadlineStats, FrameStats, HeldStats, SendCreditStats},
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
	/// Sum of current offsets of all send streams.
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
	/// What was given up at its deadline
	expired: DeadlineStats,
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
			expired: DeadlineStats::default(),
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
		let reset = send.reset(code, 0, true);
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
			Some(code) => stream.reset(code, 0, self.peer_reset_stream_at && !self.ordered),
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
		self.data_blocked_limit == Some(self.max_data)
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
		stats: &mut FrameStats,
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
		stats: &mut FrameStats,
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
			// The peer may have raised the limit since the frame was queued
			if self.can_send_data_blocked() {
				retransmits.get_or_create().data_blocked = true;
				trace!(limit = self.max_data, "DATA_BLOCKED");
				buf.write(frame::FrameType::DATA_BLOCKED);
				buf.write_var(self.max_data);
				stats.data_blocked += 1;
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
		if freed {
			// The lost ranges sent again no longer count toward the send window
			self.distribute();
		}
		datagrams
	}

	/// Whether STREAM `frame`, sent earlier, still has data a duplicate reaching the peer at
	/// `arrival` may carry
	pub(crate) fn can_duplicate(&self, frame: &frame::StreamMeta, arrival: Instant) -> bool {
		self.duplicable(frame.id, arrival)
			.is_some_and(|stream| stream.pending.unacked(frame.offsets.clone()))
	}

	/// Write STREAM frames resending what is still unacknowledged of `frames`, sent in an
	/// earlier packet, until the packet in `buf` is `max_buf_size` long, appending them to
	/// `written`
	///
	/// The duplicates are not queued for retransmission, and neither a reset stream's data nor
	/// what `arrival` finds past its deadline is sent again.
	pub(crate) fn write_duplicates(
		&self,
		arrival: Instant,
		buf: &mut Vec<u8>,
		max_buf_size: usize,
		frames: &[frame::StreamMeta],
		written: &mut StreamMetaVec,
	) {
		for frame in frames {
			if buf.len() + frame::Stream::SIZE_BOUND >= max_buf_size {
				return;
			}
			let Some(stream) = self.duplicable(frame.id, arrival) else {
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
	/// nor stopped by the peer, and there by its deadline
	fn duplicable(&self, id: StreamId, arrival: Instant) -> Option<&Send> {
		self.send
			.get(&id)?
			.as_deref()
			.filter(|stream| !stream.is_reset() && !stream.peer_stopped() && stream.arrives(arrival))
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

	/// What was given up at its deadline so far
	pub(crate) fn deadline_stats(&self) -> DeadlineStats {
		self.expired
	}

	/// Whether any queued stream or datagram has a deadline
	#[inline]
	pub(crate) fn has_deadlines(&self) -> bool {
		self.pending.has_deadlines()
	}

	/// The earliest deadline of any queued stream or datagram
	#[inline]
	pub(crate) fn next_deadline(&self) -> Option<Instant> {
		self.pending.next_deadline()
	}

	/// Whether nothing queued, nor any stream in `written`, has a deadline before `arrival`
	#[cfg(debug_assertions)]
	pub(crate) fn on_time(&self, written: &[frame::StreamMeta], arrival: Instant) -> bool {
		self.pending.next_deadline().is_none_or(|deadline| deadline >= arrival)
			&& written
				.iter()
				.filter(|frame| !frame.offsets.is_empty())
				.filter_map(|frame| self.send.get(&frame.id)?.as_deref())
				.all(|stream| stream.arrives(arrival) || matches!(stream.stopped, Some(Stop::Quiesce(_))))
	}

	/// The earliest deadline of the streams `written` sent data of
	pub(crate) fn earliest_deadline(&self, written: &[frame::StreamMeta]) -> Option<Instant> {
		written
			.iter()
			.filter(|frame| !frame.offsets.is_empty())
			.filter_map(|frame| Some(self.send.get(&frame.id)?.as_deref()?.deadline.as_deref()?.at))
			.min()
	}

	/// Give up every queued stream and datagram whose deadline falls before `arrival`, when what
	/// is sent now reaches the peer
	///
	/// Called before each packet's frames are chosen, so nothing late is written: neither what was
	/// lost, nor what waited for the congestion window.
	#[cold]
	#[inline(never)]
	pub(crate) fn expire(&mut self, arrival: Instant, pending: &mut Retransmits) {
		while let Some(late) = self.pending.pop_late(arrival) {
			match late {
				Late::Stream(id) => {
					let expired = send::Stream {
						id,
						state: self,
						pending,
						closed: false,
					}
					.expire();
					if expired {
						trace!(stream = %id, "reset at its deadline");
						self.expired.streams += 1;
					}
				}
				Late::Datagram(datagram) => {
					trace!(len = datagram.len(), "dropping datagram past its deadline");
					self.expired.datagrams += 1;
				}
			}
		}
	}

	/// Queue the data of `frames` whose stream has a deadline to send again, returning whether any
	/// was
	pub(crate) fn retransmit_due(&mut self, frames: &[frame::StreamMeta]) -> bool {
		let mut resent = false;
		for frame in frames {
			if self.earliest_deadline(std::slice::from_ref(frame)).is_some() {
				resent |= self.retransmit(frame.clone());
			}
		}
		resent
	}

	/// Count a packet resent ahead of its deadline
	pub(crate) fn count_probe(&mut self) {
		self.expired.probes += 1;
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
		if let Some(deadline) = &stream.deadline
			&& pending
		{
			self.pending.expect(deadline.at, frame.id);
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
	fn validate_receive_id(&mut self, id: StreamId) -> Result<(), TransportError> {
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

	/// Whether the streams opened here use up our own limit
	pub(super) fn local_full(&self, dir: Dir) -> bool {
		self.local_open[dir as usize] >= self.max_concurrent[dir as usize]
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
		if let Some(deadline) = stream.deadline.take() {
			self.pending.forget(deadline.at, id);
		}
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

#[inline]
pub(super) fn get_or_insert_recv<'a>(
	opt: &'a mut Option<Box<Recv>>,
	initial_window: &[u64; 2],
	id: StreamId,
) -> &'a mut Recv {
	opt.get_or_insert_with(|| Recv::new(initial_window[id.dir() as usize]))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		TransportErrorCode,
		connection::Streams,
		connection::streams::{recv, send},
		connection::waits::Counter,
	};
	use bytes::{Buf, Bytes};
	use std::task::Poll;

	fn make(side: Side) -> StreamsState {
		StreamsState::new(
			side,
			128u32.into(),
			128u32.into(),
			1024 * 1024,
			(1024 * 1024u32).into(),
			(1024 * 1024u32).into(),
		)
	}

	/// The STREAM frames [`StreamsState::write_frames`] writes into `buf`
	fn written(state: &mut StreamsState, buf: &mut Vec<u8>, payload: Range<usize>, fair: bool) -> StreamMetaVec {
		let mut written = StreamMetaVec::new();
		state.write_frames(buf, payload, fair, &mut written);
		written
	}

	/// Long-lived streams cannot hold the update batch hostage when one other stream turns over.
	#[test]
	fn held_streams_do_not_withhold_returned_credit() {
		for dir in Dir::iter() {
			let mut server = make(Side::Server);
			let mut pending = Retransmits::default();
			for index in 0..127 {
				let id = StreamId::new(Side::Client, dir, index);
				data(&mut server, id, 0, 1, false);
				assert_eq!(
					Streams::new(&mut server, &mut Retransmits::default(), false).accept(dir),
					Some(id)
				);
			}
			for index in 127..131 {
				let id = StreamId::new(Side::Client, dir, index);
				data(&mut server, id, 0, 1, true);
				assert_eq!(
					Streams::new(&mut server, &mut Retransmits::default(), false).accept(dir),
					Some(id)
				);
				let mut stream = recv(&mut server, &mut pending, id);
				let mut chunks = stream.test_reader();
				assert_eq!(chunks.next(1).unwrap().unwrap().len(), 1);
				assert!(chunks.next(1).unwrap().is_none());

				if dir == Dir::Bi {
					let mut stream = send::Stream {
						id,
						state: &mut server,
						pending: &mut pending,
						closed: false,
					};
					stream.finish().unwrap();
					stream.release();
					server.received_ack_of(
						frame::StreamMeta {
							id,
							offsets: 0..0,
							fin: true,
						},
						&mut Retransmits::default(),
					);
				}
				server.queue_max_stream_id(&mut pending);
				assert!(
					pending.max_stream_id[dir as usize],
					"the peer has spent every advertised stream"
				);
				server.write_control_frames(
					&mut Vec::new(),
					&mut pending,
					&mut ThinRetransmits::default(),
					&mut FrameStats::default(),
					1200,
				);
				assert_eq!(server.sent_max_remote[dir as usize], index + 2);
			}
		}
	}

	/// Notifications coalesce while a reader is parked, and freed streams leave no table storage.
	#[test]
	fn receive_bursts_release_stream_storage() {
		for dir in [Dir::Uni, Dir::Bi] {
			for streams in [1, 16, 128] {
				for packets in [1, 16, 256] {
					let mut server = make(Side::Server);
					let mut pending = Retransmits::default();
					for round in 0..3 {
						announce_max_streams(&mut server);
						let readers: Vec<_> = (0..streams).map(|_| Counter::new()).collect();
						let ids: Vec<_> = (0..streams)
							.map(|i| StreamId::new(Side::Client, dir, round * streams + i))
							.collect();
						for (&id, reader) in ids.iter().zip(&readers) {
							data(&mut server, id, 0, 0, false);
							server.waits.register(id, Wait::Read, reader);
							assert_eq!(
								Streams::new(&mut server, &mut Retransmits::default(), false).accept(dir),
								Some(id)
							);
						}
						for packet in 0..packets {
							for &id in &ids {
								data(&mut server, id, packet, 1, false);
							}
						}
						assert!(readers.iter().all(|reader| reader.wakes() == 1));
						assert_eq!(server.waits.stream_entries(), 0);
						assert_eq!(server.unlooked.len(), streams as usize);
						for id in ids {
							data(&mut server, id, packets, 0, true);
							// Read, cancel, and observe a reset on successive bursts of one connection.
							if round == 0 {
								let mut stream = recv(&mut server, &mut pending, id);
								let mut chunks = stream.test_reader();
								let mut bytes = 0;
								while let Some(chunk) = chunks.next(usize::MAX).unwrap() {
									bytes += chunk.len();
								}
								assert_eq!(bytes as u64, packets);
							} else if round == 1 {
								recv(&mut server, &mut pending, id).stop(0u32.into()).unwrap();
								server.stop_sending_acked(id);
							} else {
								let _ = server
									.received_reset(reset_at(id, 7, packets as u32, None), &mut Retransmits::default())
									.unwrap();
								let mut stream = recv(&mut server, &mut pending, id);
								assert_eq!(stream.received_reset(), Ok(Some(7u32.into())));
								// Reading to the reset frees the stream.
								assert_eq!(
									stream.test_reader().next(usize::MAX),
									Err(recv::Error::Reset(7u32.into()))
								);
							}
							assert!(server.recv.capacity() <= server.recv.len() * 4);
							assert!(server.unlooked.capacity() <= server.unlooked.len() * 4);
							if dir == Dir::Bi {
								let mut stream = send::Stream {
									id,
									state: &mut server,
									pending: &mut pending,
									closed: false,
								};
								stream.finish().unwrap();
								stream.release();
								server.received_ack_of(
									frame::StreamMeta {
										id,
										offsets: 0..0,
										fin: true,
									},
									&mut Retransmits::default(),
								);
								assert!(server.send.capacity() <= server.send.len() * 4);
							}
						}
						assert_eq!(server.recv.capacity(), 0, "receive slots outlived their streams");
						assert_eq!(server.send.capacity(), 0, "send slots outlived their streams");
						assert_eq!(server.unlooked.capacity(), 0, "unread index outlived its streams");
					}
				}
			}
		}
	}

	#[test]
	fn control_bursts_release_stream_storage() {
		for streams in [1, 16, 128] {
			let mut server = make(Side::Server);
			server.set_params(&TransportParameters {
				initial_max_streams_uni: (streams as u32).into(),
				initial_max_data: 1024u32.into(),
				..TransportParameters::default()
			});
			server.initial_window = [1; 2];
			server.stream_receive_window = 1;
			let mut pending = Retransmits::default();
			let mut sent = Vec::new();
			for index in 0..streams {
				let id = Streams::new(&mut server, &mut Retransmits::default(), false)
					.open(Dir::Uni, Default::default())
					.unwrap();
				let mut stream = send::Stream {
					id,
					state: &mut server,
					pending: &mut pending,
					closed: false,
				};
				assert_eq!(stream.try_write(&mut &b"x"[..]), Poll::Pending);
				stream.reset(0u32.into()).unwrap();
				sent.push(id);

				let id = StreamId::new(Side::Client, Dir::Uni, index);
				data(&mut server, id, 0, 1, false);
				let mut stream = recv(&mut server, &mut pending, id);
				let mut chunks = stream.test_reader();
				assert_eq!(chunks.next(1).unwrap().unwrap().len(), 1);
				assert!(matches!(chunks.try_next(1), Poll::Pending));

				assert!(pending.max_stream_data.contains(&id));
				recv(&mut server, &mut pending, id).stop(0u32.into()).unwrap();
				data(&mut server, id, 1, 0, true);
			}
			// Control frames retain their obligations until sent, but no capacity after draining.
			let mut stats = FrameStats::default();
			while !pending.is_empty(&server) {
				let mut written = ThinRetransmits::default();
				server.write_control_frames(&mut Vec::new(), &mut pending, &mut written, &mut stats, 128);
				if let Some(written) = written.get() {
					for (&id, &size) in &written.reset_stream {
						server.reset_acked(id, size, &mut Retransmits::default());
					}
				}
			}
			// QMux also serializes an idle batch, which discards obsolete credit updates.
			server.write_control_frames(
				&mut Vec::new(),
				&mut pending,
				&mut ThinRetransmits::default(),
				&mut stats,
				128,
			);
			for id in sent {
				send::Stream {
					id,
					state: &mut server,
					pending: &mut pending,
					closed: false,
				}
				.release();
				assert!(server.ends.capacity() <= server.ends.len() * 4);
			}
			assert_eq!(stats.reset_stream, streams);
			assert_eq!(stats.stop_sending, streams);
			assert_eq!(server.ends.capacity(), 0);
			assert!(pending.reset_stream.is_empty());
			assert_eq!(pending.stop_sending.capacity(), 0);
			assert!(pending.max_stream_data.is_empty());
			assert!(pending.stream_data_blocked.is_empty());
		}
	}

	#[test]
	fn connection_blocked_reset_churn_is_bounded() {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 512u32.into(),
			initial_max_stream_data_uni: 1024u32.into(),
			initial_max_data: 0u32.into(),
			..TransportParameters::default()
		});
		let mut pending = Retransmits::default();
		for _ in 0..512 {
			let id = Streams {
				state: &mut server,
				pending: &mut Retransmits::default(),
				closed: false,
			}
			.open(Dir::Uni, Default::default())
			.unwrap();
			let mut stream = send::Stream {
				id,
				state: &mut server,
				pending: &mut pending,
				closed: false,
			};
			assert_eq!(stream.try_write(&mut &b"blocked"[..]), Poll::Pending);
			assert_eq!(stream.try_write(&mut &b"blocked"[..]), Poll::Pending);
			assert_eq!(stream.state.admission.len(), 1);
			stream.reset(0u32.into()).unwrap();
			assert!(
				stream.state.admission.is_empty(),
				"reset writer no longer waits for credit"
			);
			assert_eq!(stream.write(&mut &b"blocked"[..]), Err(send::Error::Closed));
			server.reset_acked(id, 0, &mut Retransmits::default());
			server.end_ack_batch();
			assert!(server.send.is_empty());
			assert!(server.admission.is_empty());
		}
		assert_eq!(server.write_limit(), 0);
	}

	#[test]
	fn connection_blocked_finished_stream_is_freed_without_credit() {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 1u32.into(),
			initial_max_stream_data_uni: 1024u32.into(),
			..TransportParameters::default()
		});
		let mut pending = Retransmits::default();
		let id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.unwrap();
		let mut stream = send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		assert_eq!(stream.try_write(&mut &b"blocked"[..]), Poll::Pending);
		stream.finish().unwrap();
		assert_eq!(stream.write(&mut &b"closed"[..]), Err(send::Error::Closed));
		server.received_ack_of(
			frame::StreamMeta {
				id,
				offsets: 0..0,
				fin: true,
			},
			&mut Retransmits::default(),
		);
		assert!(server.send.is_empty());
		assert!(server.admission.is_empty());
		assert_eq!(server.write_limit(), 0);
	}

	#[test]
	fn connection_blocked_writer_observes_stop_with_a_held_window() {
		for peer_credit in [false, true] {
			let mut server = make(Side::Server);
			server.send_window = 1;
			server.set_params(&TransportParameters {
				initial_max_streams_uni: 2u32.into(),
				initial_max_stream_data_uni: 1024u32.into(),
				initial_max_data: if peer_credit { 1u32.into() } else { 1024u32.into() },
				..TransportParameters::default()
			});
			let mut pending = Retransmits::default();
			let holder = Streams {
				state: &mut server,
				pending: &mut Retransmits::default(),
				closed: false,
			}
			.open(Dir::Uni, Default::default())
			.unwrap();
			assert_eq!(
				send::Stream {
					id: holder,
					state: &mut server,
					pending: &mut pending,
					closed: false
				}
				.write(&mut &b"x"[..]),
				Ok(1)
			);
			let id = Streams {
				state: &mut server,
				pending: &mut Retransmits::default(),
				closed: false,
			}
			.open(Dir::Uni, Default::default())
			.unwrap();
			let mut stream = send::Stream {
				id,
				state: &mut server,
				pending: &mut pending,
				closed: false,
			};
			let (write, end) = (Counter::new(), Counter::new());
			assert!(stream.poll_write(&write, &mut &b"blocked"[..]).is_pending());
			assert!(stream.poll_end(&end).is_pending());
			let code = 7u32.into();
			stream
				.state
				.received_stop_sending(id, code, &mut Retransmits::default())
				.unwrap();
			assert_eq!((write.wakes(), end.wakes()), (1, 1));
			assert_eq!(stream.poll_end(&end), Poll::Ready(Ok(send::End::Stopped(code))));
			assert_eq!(stream.write(&mut &b"stopped"[..]), Err(send::Error::Stopped(code)));
			assert_eq!(stream.write(&mut &[][..]), Err(send::Error::Stopped(code)));
			let mut chunk = Bytes::from_static(b"stopped");
			assert_eq!(stream.write(&mut chunk), Err(send::Error::Stopped(code)));
			assert_eq!(chunk, b"stopped"[..]);
			// The stop still wins once the connection ended
			stream.closed = true;
			assert_eq!(stream.write(&mut &b"closed"[..]), Err(send::Error::Stopped(code)));
			stream.closed = false;
			assert!(stream.state.admission.is_empty());
			assert_eq!(stream.state.write_limit(), 0);
			assert_eq!(stream.state.send[&holder].as_ref().unwrap().pending.buffered(), 1);
		}
	}

	#[test]
	fn connection_blocked_credit_wakes_only_live_writers_once() {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 4u32.into(),
			initial_max_stream_data_uni: 1024u32.into(),
			..TransportParameters::default()
		});
		let mut pending = Retransmits::default();
		let writers: Vec<_> = (0..4).map(|_| Counter::new()).collect();
		let ids: Vec<_> = writers
			.iter()
			.map(|writer| {
				let id = Streams {
					state: &mut server,
					pending: &mut Retransmits::default(),
					closed: false,
				}
				.open(Dir::Uni, Default::default())
				.unwrap();
				let mut stream = send::Stream {
					id,
					state: &mut server,
					pending: &mut pending,
					closed: false,
				};
				assert_eq!(stream.try_write(&mut &b"x"[..]), Poll::Pending);
				assert!(stream.poll_write(writer, &mut &b"x"[..]).is_pending());
				id
			})
			.collect();
		server
			.received_stop_sending(ids[0], 9u32.into(), &mut Retransmits::default())
			.unwrap();
		send::Stream {
			id: ids[1],
			state: &mut server,
			pending: &mut pending,
			closed: false,
		}
		.reset(0u32.into())
		.unwrap();
		send::Stream {
			id: ids[2],
			state: &mut server,
			pending: &mut pending,
			closed: false,
		}
		.finish()
		.unwrap();
		// Late stream credit must not register a terminal writer again.
		for &id in &ids[..3] {
			server
				.received_max_stream_data(id, 2048, &mut Retransmits::default())
				.unwrap();
		}
		let wakes = |writers: &[Counter]| writers.iter().map(Counter::wakes).collect::<Vec<_>>();
		let before = wakes(&writers);
		assert_eq!(before[3], 0);
		assert_eq!(server.admission.len(), 1);
		server.received_max_data(1024u32.into());
		let mut expected = before;
		expected[3] = 1;
		assert_eq!(wakes(&writers), expected, "only the live writer wakes");
		assert!(server.admission.is_empty());
	}

	/// A write blocked on the peer's credit starts one episode per limit, timed from the first
	/// `now` that sees it until the credit or close that ends it.
	#[test]
	fn send_credit_stalls_time_waits_on_the_peer() {
		let at = |secs| Instant::ZERO.saturating_add(Duration::from_secs(secs));
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 1u32.into(),
			initial_max_stream_data_uni: 1024u32.into(),
			initial_max_data: 4u32.into(),
			..TransportParameters::default()
		});
		let mut pending = Retransmits::default();
		let id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.unwrap();
		let mut write = |server: &mut StreamsState, data: &[u8]| {
			send::Stream {
				id,
				state: server,
				pending: &mut pending,
				closed: false,
			}
			.try_write(&mut &data[..])
		};
		let stats = |server: &StreamsState| {
			let stats = server.send_credit_stats();
			(stats.stalls, stats.stalled)
		};

		// Taking the last credited byte is no wait.
		assert_eq!(write(&mut server, b"abcd"), Poll::Ready(Ok(4)));
		server.observe_credit(at(1), false);
		assert_eq!(stats(&server), (0, Duration::ZERO));

		assert_eq!(write(&mut server, b"e"), Poll::Pending);
		assert_eq!(stats(&server), (1, Duration::ZERO));
		server.observe_credit(at(2), false);
		// Retrying at the same limit continues the episode.
		assert_eq!(write(&mut server, b"e"), Poll::Pending);
		server.observe_credit(at(5), false);
		assert_eq!(stats(&server), (1, Duration::from_secs(3)));

		server.received_max_data(8u32.into());
		server.observe_credit(at(6), false);
		server.observe_credit(at(9), false);
		assert_eq!(stats(&server), (1, Duration::from_secs(4)));

		assert_eq!(write(&mut server, b"efghi"), Poll::Ready(Ok(4)));
		assert_eq!(write(&mut server, b"i"), Poll::Pending);
		server.observe_credit(at(10), false);
		server.observe_credit(at(12), true);
		server.observe_credit(at(20), true);
		assert_eq!(stats(&server), (2, Duration::from_secs(6)));
	}

	/// A write held only by the local send window, or one whose writer gave up, is no wait on the
	/// peer.
	#[test]
	fn send_credit_stalls_ignore_the_local_window_and_departed_writers() {
		let at = |secs| Instant::ZERO.saturating_add(Duration::from_secs(secs));
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 2u32.into(),
			initial_max_stream_data_uni: 1024u32.into(),
			initial_max_data: 1024u32.into(),
			..TransportParameters::default()
		});
		server.send_window = 4;
		let mut pending = Retransmits::default();
		let open = |server: &mut StreamsState| {
			Streams {
				state: server,
				pending: &mut Retransmits::default(),
				closed: false,
			}
			.open(Dir::Uni, Default::default())
			.unwrap()
		};
		let (first, second) = (open(&mut server), open(&mut server));
		fn stream<'a>(server: &'a mut StreamsState, pending: &'a mut Retransmits, id: StreamId) -> send::Stream<'a> {
			send::Stream {
				id,
				state: server,
				pending,
				closed: false,
			}
		}
		let written = stream(&mut server, &mut pending, first).try_write(&mut &b"abcde"[..]);
		assert_eq!(written, Poll::Ready(Ok(4)));
		let written = stream(&mut server, &mut pending, first).try_write(&mut &b"e"[..]);
		assert_eq!(written, Poll::Pending);
		server.observe_credit(at(1), false);
		server.observe_credit(at(2), false);
		assert_eq!(server.send_credit_stats().stalls, 0);
		assert_eq!(server.send_credit_stats().stalled, Duration::ZERO);

		// Credit runs out too, so the wait counts, until its last writer resets.
		server.max_data = server.data_sent;
		let written = stream(&mut server, &mut pending, second).try_write(&mut &b"x"[..]);
		assert_eq!(written, Poll::Pending);
		stream(&mut server, &mut pending, first).reset(0u32.into()).unwrap();
		server.observe_credit(at(3), false);
		stream(&mut server, &mut pending, second).reset(0u32.into()).unwrap();
		server.observe_credit(at(5), false);
		server.observe_credit(at(9), false);
		assert_eq!(server.send_credit_stats().stalls, 1);
		assert_eq!(server.send_credit_stats().stalled, Duration::from_secs(2));
	}

	/// A writer blocking at the limit an earlier, departed writer blocked at starts a new episode,
	/// though it queues no new DATA_BLOCKED.
	#[test]
	fn send_credit_stalls_count_a_new_writer_at_the_same_limit() {
		let at = |secs| Instant::ZERO.saturating_add(Duration::from_secs(secs));
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 2u32.into(),
			initial_max_stream_data_uni: 1024u32.into(),
			initial_max_data: 4u32.into(),
			..TransportParameters::default()
		});
		let mut pending = Retransmits::default();
		let open = |server: &mut StreamsState| {
			Streams {
				state: server,
				pending: &mut Retransmits::default(),
				closed: false,
			}
			.open(Dir::Uni, Default::default())
			.unwrap()
		};
		let (first, second) = (open(&mut server), open(&mut server));
		fn stream<'a>(server: &'a mut StreamsState, pending: &'a mut Retransmits, id: StreamId) -> send::Stream<'a> {
			send::Stream {
				id,
				state: server,
				pending,
				closed: false,
			}
		}
		let written = stream(&mut server, &mut pending, first).try_write(&mut &b"abcde"[..]);
		assert_eq!(written, Poll::Ready(Ok(4)));
		let written = stream(&mut server, &mut pending, first).try_write(&mut &b"e"[..]);
		assert_eq!(written, Poll::Pending);
		server.observe_credit(at(1), false);
		stream(&mut server, &mut pending, first).reset(0u32.into()).unwrap();
		server.observe_credit(at(2), false);

		let written = stream(&mut server, &mut pending, second).try_write(&mut &b"x"[..]);
		assert_eq!(written, Poll::Pending);
		server.observe_credit(at(4), false);
		server.observe_credit(at(7), false);
		assert_eq!(server.send_credit_stats().stalls, 2);
		assert_eq!(server.send_credit_stats().stalled, Duration::from_secs(4));
	}

	#[test]
	fn send_window_retains_selectively_acked_data() {
		let mut server = make(Side::Server);
		server.send_window = 24;
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 1u32.into(),
			initial_max_data: 1000u32.into(),
			initial_max_stream_data_uni: 1000u32.into(),
			..TransportParameters::default()
		});
		let mut pending = Retransmits::default();
		let id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.unwrap();
		send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		}
		.write(&mut &[42; 24][..])
		.unwrap();
		let send = server.send.get_mut(&id).unwrap().as_mut().unwrap();
		assert_eq!(send.pending.poll_transmit(16).0, 0..16);
		assert_eq!(send.pending.poll_transmit(16).0, 16..24);

		server.received_ack_of(
			frame::StreamMeta {
				id,
				offsets: 16..23,
				fin: false,
			},
			&mut Retransmits::default(),
		);
		server.end_ack_batch();
		assert_eq!(server.write_limit(), 0, "acknowledged suffix still occupies storage");
		server.received_ack_of(
			frame::StreamMeta {
				id,
				offsets: 0..16,
				fin: false,
			},
			&mut Retransmits::default(),
		);
		server.end_ack_batch();
		assert_eq!(
			server.write_limit(),
			0,
			"partial prefix keeps the original Bytes allocation"
		);
		server.received_ack_of(
			frame::StreamMeta {
				id,
				offsets: 23..24,
				fin: false,
			},
			&mut Retransmits::default(),
		);
		server.end_ack_batch();
		assert_eq!(server.write_limit(), 24);
		send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		}
		.write(&mut &[7; 24][..])
		.unwrap();
		assert_eq!(server.write_limit(), 0);
	}

	/// A write split by stream credit never takes more of the window than its own length
	#[test]
	fn send_window_retains_a_split_write() {
		for drained in [false, true] {
			let mut server = make(Side::Server);
			server.send_window = 1000;
			server.set_params(&TransportParameters {
				initial_max_streams_uni: 1u32.into(),
				initial_max_data: 5000u32.into(),
				initial_max_stream_data_uni: 600u32.into(),
				..TransportParameters::default()
			});
			let mut pending = Retransmits::default();
			let id = Streams::new(&mut server, &mut pending, false)
				.open(Dir::Uni, Default::default())
				.unwrap();
			let mut data = Bytes::from(vec![7; 1000]);
			let mut buf = Vec::new();
			let mut write = |server: &mut StreamsState| {
				let written = send::Stream::new(id, server, &mut pending, false)
					.write(&mut data)
					.unwrap();
				self::written(server, &mut buf, 0..1200, true);
				written
			};
			let ack = |server: &mut StreamsState, offsets: Range<u64>| {
				server.received_ack_of(
					frame::StreamMeta {
						id,
						offsets,
						fin: false,
					},
					&mut Retransmits::default(),
				);
				server.end_ack_batch();
			};
			assert_eq!(write(&mut server), 600);
			if drained {
				ack(&mut server, 0..600);
			}
			server
				.received_max_stream_data(id, 5000, &mut Retransmits::default())
				.unwrap();
			assert_eq!(write(&mut server), 400);
			if !drained {
				ack(&mut server, 0..600);
			}
			// A released start stays released, and the rest is copied
			assert_eq!(server.write_limit(), if drained { 600 } else { 0 });
			ack(&mut server, 600..1000);
			assert_eq!(server.write_limit(), 1000);
		}
	}

	/// A loss that joins two lost ranges wakes the writer waiting on the room it frees
	#[test]
	fn joined_losses_wake_a_blocked_writer() {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 1u32.into(),
			initial_max_data: 5000u32.into(),
			initial_max_stream_data_uni: 5000u32.into(),
			..TransportParameters::default()
		});
		let mut pending = Retransmits::default();
		let id = Streams::new(&mut server, &mut pending, false)
			.open(Dir::Uni, Default::default())
			.unwrap();
		send::Stream::new(id, &mut server, &mut pending, false)
			.write(&mut &[7; 300][..])
			.unwrap();
		let mut buf = Vec::new();
		written(&mut server, &mut buf, 0..1200, true);

		let lose = |server: &mut StreamsState, offsets: Range<u64>| {
			server.retransmit(frame::StreamMeta {
				id,
				offsets,
				fin: false,
			});
		};
		lose(&mut server, 0..100);
		lose(&mut server, 200..300);
		// Tracking the two lost ranges fills what the data left of the window
		server.send_window = server.buffered_data;
		let writer = Counter::new();
		assert!(
			send::Stream::new(id, &mut server, &mut pending, false)
				.poll_write(&writer, &mut &[7; 1][..])
				.is_pending()
		);
		assert_eq!(writer.wakes(), 0);

		lose(&mut server, 100..200);
		assert!(server.write_limit() > 0);
		assert_eq!(writer.wakes(), 1);
		assert_eq!(
			send::Stream::new(id, &mut server, &mut pending, false).write(&mut &[7; 1][..]),
			Ok(1)
		);
	}

	/// A bandwidth probe resends nothing that would arrive past its stream's deadline
	#[test]
	fn late_data_is_not_duplicated() {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 1u32.into(),
			initial_max_data: 1000u32.into(),
			initial_max_stream_data_uni: 1000u32.into(),
			..TransportParameters::default()
		});
		let mut pending = Retransmits::default();
		let id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.unwrap();
		let mut stream = send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		stream.write(&mut &[42; 24][..]).unwrap();
		let deadline = Instant::now();
		stream
			.set_deadline(Some(send::Deadline::new(deadline, 0u32.into())))
			.unwrap();
		let sent = written(&mut server, &mut Vec::with_capacity(1000), 0..1000, true);

		let late = deadline.saturating_add(Duration::from_nanos(1));
		for (arrival, resent) in [(deadline, true), (late, false)] {
			assert_eq!(server.can_duplicate(&sent[0], arrival), resent);
			let mut again = StreamMetaVec::new();
			server.write_duplicates(arrival, &mut Vec::with_capacity(1000), 1000, &sent, &mut again);
			assert_eq!(!again.is_empty(), resent);
		}
	}

	/// A bandwidth probe's duplicate can deliver a lost range before its retransmission is sent,
	/// which then has nothing left to send
	#[test]
	fn ack_cancels_queued_retransmit() {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 1u32.into(),
			initial_max_data: 1000u32.into(),
			initial_max_stream_data_uni: 1000u32.into(),
			..TransportParameters::default()
		});
		let mut pending = Retransmits::default();
		let id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.unwrap();
		send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		}
		.write(&mut &[42; 24][..])
		.unwrap();
		let mut buf = Vec::with_capacity(1000);
		let sent = written(&mut server, &mut buf, 0..1000, true);
		assert_eq!(sent.len(), 1);

		server.retransmit(sent[0].clone());
		assert!(server.can_send_stream_data());
		server.received_ack_of(sent[0].clone(), &mut Retransmits::default());
		assert!(!server.can_send_stream_data());
		buf.clear();
		assert!(written(&mut server, &mut buf, 0..1000, true).is_empty());
	}

	#[test]
	fn reset_releases_retained_send_storage() {
		let mut server = make(Side::Server);
		server.send_window = 24;
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 1u32.into(),
			initial_max_data: 1000u32.into(),
			initial_max_stream_data_uni: 1000u32.into(),
			..TransportParameters::default()
		});
		let mut pending = Retransmits::default();
		let id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.unwrap();
		send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		}
		.write(&mut &[42; 24][..])
		.unwrap();
		let send = server.send.get_mut(&id).unwrap().as_mut().unwrap();
		send.pending.poll_transmit(16);
		send.pending.poll_transmit(16);
		server.received_ack_of(
			frame::StreamMeta {
				id,
				offsets: 16..23,
				fin: false,
			},
			&mut Retransmits::default(),
		);
		send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		}
		.reset(0u32.into())
		.unwrap();

		let send = server.send.get_mut(&id).unwrap().as_mut().unwrap();
		assert!(
			send.pending.is_fully_acked(),
			"reset must release the abandoned allocation"
		);
		assert_eq!(
			send.reset_frame(id, false).unwrap().final_offset,
			VarInt(24),
			"RESET_STREAM must retain its final offset"
		);
		assert_eq!(server.write_limit(), 24);
		server.retransmit(frame::StreamMeta {
			id,
			offsets: 0..16,
			fin: false,
		});
		server.received_ack_of(
			frame::StreamMeta {
				id,
				offsets: 0..16,
				fin: false,
			},
			&mut Retransmits::default(),
		);
		assert!(!server.send[&id].as_ref().unwrap().is_pending());
		assert_eq!(server.write_limit(), 24);
	}

	#[test]
	fn trivial_flow_control() {
		let mut client = StreamsState::new(
			Side::Client,
			1u32.into(),
			1u32.into(),
			1024 * 1024,
			(1024 * 1024u32).into(),
			(1024 * 1024u32).into(),
		);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		let initial_max = client.local_max_data;
		const MESSAGE_SIZE: usize = 2048;
		assert!(
			!client
				.received(
					frame::Stream {
						id,
						offset: 0,
						fin: true,
						data: Bytes::from_static(&[0; MESSAGE_SIZE]),
					},
					&mut Retransmits::default()
				)
				.unwrap()
		);
		assert_eq!(client.data_recvd, 2048);
		assert_eq!(client.local_max_data - initial_max, 0);

		let transmit = Counter::new();
		client.waits.register_transmit(&transmit);
		let mut pending = Retransmits::default();
		let mut recv = recv::Stream {
			id,
			state: &mut client,
			pending: &mut pending,
		};

		let mut lease = recv.lease(1).unwrap();
		assert!(lease.is_fin());
		assert_eq!(lease.remaining(), MESSAGE_SIZE);
		lease.advance(MESSAGE_SIZE);
		assert_eq!(transmit.wakes(), 0);
		recv.release(lease);
		assert_eq!(transmit.wakes(), 1);
		assert!(pending.max_stream_id[Dir::Uni as usize]);
		assert_eq!(client.local_max_data - initial_max, MESSAGE_SIZE as u64);
	}

	/// Stopping a stream whose final size is known frees it, so its stream ID credit goes out at
	/// once instead of waiting for the next packet to arrive.
	#[test]
	fn stop_after_reset_issues_stream_credit() {
		let mut client = StreamsState::new(
			Side::Client,
			1u32.into(),
			1u32.into(),
			1024 * 1024,
			(1024 * 1024u32).into(),
			(1024 * 1024u32).into(),
		);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		assert!(
			!client
				.received_reset(
					frame::ResetStream {
						id,
						error_code: 0u32.into(),
						final_offset: 0u32.into(),
						reliable_size: None,
					},
					&mut Retransmits::default()
				)
				.unwrap()
		);

		let mut pending = Retransmits::default();
		recv::Stream {
			id,
			state: &mut client,
			pending: &mut pending,
		}
		.stop(0u32.into())
		.unwrap();
		assert!(pending.max_stream_id[Dir::Uni as usize]);
	}

	#[test]
	fn reset_flow_control() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		let initial_max = client.local_max_data;
		assert!(
			!client
				.received(
					frame::Stream {
						id,
						offset: 0,
						fin: false,
						data: Bytes::from_static(&[0; 2048]),
					},
					&mut Retransmits::default()
				)
				.unwrap()
		);
		assert_eq!(client.data_recvd, 2048);
		assert_eq!(client.local_max_data - initial_max, 0);

		let mut pending = Retransmits::default();
		let mut recv = recv::Stream {
			id,
			state: &mut client,
			pending: &mut pending,
		};

		let mut chunks = recv.test_reader();
		chunks.next(1024).unwrap();

		assert_eq!(client.local_max_data - initial_max, 1024);
		assert!(
			!client
				.received_reset(
					frame::ResetStream {
						id,
						error_code: 0u32.into(),
						final_offset: 4096u32.into(),
						reliable_size: None,
					},
					&mut Retransmits::default()
				)
				.unwrap()
		);

		assert_eq!(client.data_recvd, 4096);
		assert_eq!(client.local_max_data - initial_max, 3072);

		// The unread half of the lease keeps its credit until release.
		let mut recv = recv::Stream {
			id,
			state: &mut client,
			pending: &mut pending,
		};
		let mut tail = recv.lease(1024).unwrap();
		assert_eq!(tail.remaining(), 1024);
		tail.advance(1024);
		assert_eq!(recv.state.local_max_data - initial_max, 3072);
		recv.release(tail);
		assert_eq!(recv.state.local_max_data - initial_max, 4096);
		assert_eq!(recv.lease(1).err(), Some(crate::recv::Error::Reset(0u32.into())));
		assert_eq!(recv.received_reset(), Err(crate::recv::Error::Closed));
		assert_eq!(client.data_recvd, 4096);
		assert_eq!(client.local_max_data - initial_max, 4096);
	}

	#[test]
	fn reset_after_empty_frame_flow_control() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		let initial_max = client.local_max_data;
		assert!(
			!client
				.received(
					frame::Stream {
						id,
						offset: 4096,
						fin: false,
						data: Bytes::from_static(&[0; 0]),
					},
					&mut Retransmits::default()
				)
				.unwrap()
		);
		assert_eq!(client.data_recvd, 4096);
		assert_eq!(client.local_max_data - initial_max, 0);
		assert!(
			!client
				.received_reset(
					frame::ResetStream {
						id,
						error_code: 0u32.into(),
						final_offset: 4096u32.into(),
						reliable_size: None,
					},
					&mut Retransmits::default()
				)
				.unwrap()
		);
		assert_eq!(client.data_recvd, 4096);
		assert_eq!(client.local_max_data - initial_max, 4096);
	}

	#[test]
	fn duplicate_reset_flow_control() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		assert!(
			!client
				.received_reset(
					frame::ResetStream {
						id,
						error_code: 0u32.into(),
						final_offset: 4096u32.into(),
						reliable_size: None,
					},
					&mut Retransmits::default()
				)
				.unwrap()
		);
		assert_eq!(client.data_recvd, 4096);
		assert!(
			!client
				.received_reset(
					frame::ResetStream {
						id,
						error_code: 0u32.into(),
						final_offset: 4096u32.into(),
						reliable_size: None,
					},
					&mut Retransmits::default()
				)
				.unwrap()
		);
		assert_eq!(client.data_recvd, 4096);
	}

	#[test]
	fn recv_stopped() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		let initial_max = client.local_max_data;
		assert!(
			!client
				.received(
					frame::Stream {
						id,
						offset: 0,
						fin: false,
						data: Bytes::from_static(&[0; 32]),
					},
					&mut Retransmits::default()
				)
				.unwrap()
		);
		assert_eq!(client.local_max_data, initial_max);

		let mut pending = Retransmits::default();
		let mut recv = recv::Stream {
			id,
			state: &mut client,
			pending: &mut pending,
		};

		recv.stop(0u32.into()).unwrap();
		assert_eq!(recv.pending.stop_sending.len(), 1);
		assert!(!recv.pending.max_data);

		assert!(recv.stop(0u32.into()).is_err());
		assert_eq!(recv.lease(1).err(), Some(recv::Error::Closed));

		assert_eq!(client.local_max_data - initial_max, 32);
		assert!(
			!client
				.received(
					frame::Stream {
						id,
						offset: 32,
						fin: true,
						data: Bytes::from_static(&[0; 16]),
					},
					&mut Retransmits::default()
				)
				.unwrap()
		);
		assert_eq!(client.local_max_data - initial_max, 48);
		assert!(client.recv.contains_key(&id), "its STOP_SENDING is owed");
		client.stop_sending_acked(id);
		assert!(!client.recv.contains_key(&id));
	}

	#[test]
	fn stopped_reset() {
		for final_offset in [32u32, 48] {
			let mut client = make(Side::Client);
			let initial_max_data = client.local_max_data;
			let id = StreamId::new(Side::Server, Dir::Uni, 0);
			// Server opens stream
			assert!(
				!client
					.received(
						frame::Stream {
							id,
							offset: 0,
							fin: false,
							data: Bytes::from_static(&[0; 32])
						},
						&mut Retransmits::default()
					)
					.unwrap()
			);

			let mut pending = Retransmits::default();
			let mut recv = recv::Stream {
				id,
				state: &mut client,
				pending: &mut pending,
			};

			recv.stop(0u32.into()).unwrap();
			assert_eq!(pending.stop_sending.len(), 1);
			assert!(!pending.max_data);
			assert_eq!(client.local_max_data, initial_max_data + 32);

			// Server complies
			let prev_max = client.max_remote[Dir::Uni as usize];
			assert!(
				!client
					.received_reset(
						frame::ResetStream {
							id,
							error_code: 0u32.into(),
							final_offset: final_offset.into(),
							reliable_size: None,
						},
						&mut Retransmits::default()
					)
					.unwrap()
			);
			assert_eq!(
				client.max_remote[Dir::Uni as usize],
				prev_max,
				"its STOP_SENDING is owed"
			);
			client.stop_sending_acked(id);
			assert!(!client.recv.contains_key(&id), "stream state is freed");
			assert_eq!(client.max_remote[Dir::Uni as usize], prev_max + 1);
			assert_eq!(client.data_recvd, u64::from(final_offset));
			assert_eq!(client.local_max_data, initial_max_data + u64::from(final_offset));
		}
	}

	#[test]
	fn send_stopped() {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 1u32.into(),
			initial_max_data: 42u32.into(),
			initial_max_stream_data_uni: 42u32.into(),
			..TransportParameters::default()
		});

		let mut pending = Retransmits::default();
		let id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.unwrap();

		let mut stream = send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};

		let error_code = 0u32.into();
		let end = Counter::new();
		assert!(stream.poll_end(&end).is_pending());
		stream
			.state
			.received_stop_sending(id, error_code, &mut Retransmits::default())
			.unwrap();
		assert_eq!(end.wakes(), 1);
		assert_eq!(stream.poll_end(&end), Poll::Ready(Ok(send::End::Stopped(error_code))));

		assert_eq!(stream.write(&mut &[][..]), Err(send::Error::Stopped(error_code)));

		// The stop still wins once the stream was reset
		stream.reset(0u32.into()).unwrap();
		assert_eq!(stream.write(&mut &[][..]), Err(send::Error::Stopped(error_code)));

		// A duplicate frame is a no-op, so it wakes nobody parked on the stream
		let (write, end) = (Counter::new(), Counter::new());
		stream.state.waits.register(id, Wait::Write, &write);
		stream.state.waits.register(id, Wait::End, &end);
		stream
			.state
			.received_stop_sending(id, error_code, &mut Retransmits::default())
			.unwrap();
		assert_eq!((write.wakes(), end.wakes()), (0, 0));
	}

	#[test]
	fn final_offset_flow_control() {
		let mut client = make(Side::Client);
		assert_eq!(
			client
				.received_reset(
					frame::ResetStream {
						id: StreamId::new(Side::Server, Dir::Uni, 0),
						error_code: 0u32.into(),
						final_offset: VarInt::MAX,
						reliable_size: None,
					},
					&mut Retransmits::default()
				)
				.unwrap_err()
				.code,
			TransportErrorCode::FLOW_CONTROL_ERROR
		);
	}

	#[test]
	fn stream_priority() {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_bidi: 3u32.into(),
			initial_max_data: 10u32.into(),
			initial_max_stream_data_bidi_remote: 10u32.into(),
			..TransportParameters::default()
		});

		let mut pending = Retransmits::default();
		let mut streams = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		};

		let id_high = streams.open(Dir::Bi, Default::default()).unwrap();
		let id_mid = streams.open(Dir::Bi, Default::default()).unwrap();
		let id_low = streams.open(Dir::Bi, Default::default()).unwrap();

		let mut mid = send::Stream {
			id: id_mid,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		mid.write(&mut &b"mid"[..]).unwrap();

		let mut low = send::Stream {
			id: id_low,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		low.set_priority(-1).unwrap();
		low.write(&mut &b"low"[..]).unwrap();

		let mut high = send::Stream {
			id: id_high,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		high.set_priority(1).unwrap();
		high.write(&mut &b"high"[..]).unwrap();

		let mut buf = Vec::with_capacity(40);
		let meta = written(&mut server, &mut buf, 0..40, true);
		assert_eq!(meta[0].id, id_high);
		assert_eq!(meta[1].id, id_mid);
		assert_eq!(meta[2].id, id_low);

		assert!(!server.can_send_stream_data());
		assert_eq!(server.pending.len(), 0);
	}

	#[test]
	fn retransmit_stream_priority() {
		for fair in [true, false] {
			let mut server = make(Side::Server);
			server.set_params(&TransportParameters {
				initial_max_streams_bidi: 2u32.into(),
				initial_max_data: 10u32.into(),
				initial_max_stream_data_bidi_remote: 10u32.into(),
				..TransportParameters::default()
			});

			let mut pending = Retransmits::default();
			let mut streams = Streams {
				state: &mut server,
				pending: &mut Retransmits::default(),
				closed: false,
			};
			let id_low = streams.open(Dir::Bi, Default::default()).unwrap();
			let id_high = streams.open(Dir::Bi, Default::default()).unwrap();

			let mut low = send::Stream {
				id: id_low,
				state: &mut server,
				pending: &mut pending,
				closed: false,
			};
			low.set_priority(-1).unwrap();
			assert_eq!(low.write(&mut &b"low"[..]).unwrap(), 3);

			let mut buf = Vec::with_capacity(40);
			let mut sent = written(&mut server, &mut buf, 0..40, fair);
			assert_eq!(sent.len(), 1);
			let lost = sent.pop().unwrap();
			assert_eq!(lost.id, id_low);
			assert_eq!(lost.offsets, 0..3);
			// An existing queue entry would skip retransmit's priority assignment.
			assert!(!server.can_send_stream_data());
			assert_eq!(server.pending.len(), 0);

			server.retransmit(lost);
			assert_eq!(server.pending.len(), 1);

			let mut high = send::Stream {
				id: id_high,
				state: &mut server,
				pending: &mut pending,
				closed: false,
			};
			high.set_priority(1).unwrap();
			assert_eq!(high.write(&mut &b"high"[..]).unwrap(), 4);

			buf.clear();
			let sent = written(&mut server, &mut buf, 0..40, fair);
			assert_eq!(sent.len(), 2);
			assert_eq!(sent[0].id, id_high);
			assert_eq!(sent[0].offsets, 0..4);
			assert_eq!(sent[1].id, id_low);
			assert_eq!(sent[1].offsets, 0..3);
			assert!(!server.can_send_stream_data());
			assert_eq!(server.pending.len(), 0);
		}
	}

	#[test]
	fn requeue_stream_priority() {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_bidi: 3u32.into(),
			initial_max_data: 1000u32.into(),
			initial_max_stream_data_bidi_remote: 1000u32.into(),
			..TransportParameters::default()
		});

		let mut pending = Retransmits::default();
		let mut streams = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		};

		let id_high = streams.open(Dir::Bi, Default::default()).unwrap();
		let id_mid = streams.open(Dir::Bi, Default::default()).unwrap();

		let mut mid = send::Stream {
			id: id_mid,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		assert_eq!(mid.write(&mut &b"mid"[..]).unwrap(), 3);
		assert_eq!(server.pending.len(), 1);

		let mut high = send::Stream {
			id: id_high,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		high.set_priority(1).unwrap();
		assert_eq!(high.write(&mut &[0; 200][..]).unwrap(), 200);
		assert_eq!(server.pending.len(), 2);

		// Lowering the queued high priority stream moves it behind mid at once.
		let mut high = send::Stream {
			id: id_high,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		high.set_priority(-1).unwrap();
		assert_eq!(server.pending.len(), 2);

		let mut buf = Vec::with_capacity(1000);
		let meta = written(&mut server, &mut buf, 0..1000, true);
		assert_eq!(meta.len(), 2);
		assert_eq!(meta[0].id, id_mid);
		assert_eq!(meta[1].id, id_high);

		assert!(!server.can_send_stream_data());
		assert_eq!(server.pending.len(), 0);
	}

	/// A stream starved behind higher priorities that keep requeueing sends next once raised
	/// above them, without waiting to be popped at its old priority.
	#[test]
	fn raising_a_starved_stream_sends_it_next() {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_bidi: 3u32.into(),
			initial_max_data: 1000u32.into(),
			initial_max_stream_data_bidi_remote: 1000u32.into(),
			..TransportParameters::default()
		});

		let mut pending = Retransmits::default();
		let mut streams = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		};
		let ids: Vec<_> = (0..3)
			.map(|_| streams.open(Dir::Bi, Default::default()).unwrap())
			.collect();
		let (busy, starved) = (&ids[..2], ids[2]);

		for (&id, priority) in ids.iter().zip([5, 5, 0]) {
			let mut stream = send::Stream {
				id,
				state: &mut server,
				pending: &mut pending,
				closed: false,
			};
			stream.set_priority(priority).unwrap();
			stream.write(&mut &[0; 200][..]).unwrap();
		}

		let mut buf = Vec::with_capacity(1000);
		for _ in 0..4 {
			let start = buf.len();
			let meta = written(&mut server, &mut buf, start..start + 40, true);
			assert!(busy.contains(&meta[0].id), "{meta:?}");
		}

		send::Stream {
			id: starved,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		}
		.set_priority(10)
		.unwrap();
		let start = buf.len();
		let meta = written(&mut server, &mut buf, start..start + 40, true);
		assert_eq!(meta[0].id, starved);
	}

	#[test]
	fn same_stream_priority() {
		for fair in [true, false] {
			let mut server = make(Side::Server);
			server.set_params(&TransportParameters {
				initial_max_streams_bidi: 3u32.into(),
				initial_max_data: 300u32.into(),
				initial_max_stream_data_bidi_remote: 300u32.into(),
				..TransportParameters::default()
			});

			let mut pending = Retransmits::default();
			let mut streams = Streams {
				state: &mut server,
				pending: &mut Retransmits::default(),
				closed: false,
			};

			// a, b and c all have the same priority
			let id_a = streams.open(Dir::Bi, Default::default()).unwrap();
			let id_b = streams.open(Dir::Bi, Default::default()).unwrap();
			let id_c = streams.open(Dir::Bi, Default::default()).unwrap();

			let mut stream_a = send::Stream {
				id: id_a,
				state: &mut server,
				pending: &mut pending,
				closed: false,
			};
			stream_a.write(&mut &[b'a'; 100][..]).unwrap();

			let mut stream_b = send::Stream {
				id: id_b,
				state: &mut server,
				pending: &mut pending,
				closed: false,
			};
			stream_b.write(&mut &[b'b'; 100][..]).unwrap();

			let mut stream_c = send::Stream {
				id: id_c,
				state: &mut server,
				pending: &mut pending,
				closed: false,
			};
			stream_c.write(&mut &[b'c'; 100][..]).unwrap();

			let mut metas = vec![];
			let mut buf = Vec::with_capacity(1024);

			// loop until all the streams are written
			loop {
				let buf_len = buf.len();
				let meta = written(&mut server, &mut buf, buf_len..buf_len + 40, fair);
				if meta.is_empty() {
					break;
				}
				metas.extend(meta);
			}

			assert!(!server.can_send_stream_data());
			assert_eq!(server.pending.len(), 0);

			let stream_ids = metas.iter().map(|m| m.id).collect::<Vec<_>>();
			if fair {
				// When fairness is enabled, if we run out of buffer space to write out a stream,
				// the stream is re-queued after all the streams with the same priority.
				assert_eq!(stream_ids, vec![id_a, id_b, id_c, id_a, id_b, id_c, id_a, id_b, id_c]);
			} else {
				// When fairness is disabled the stream is re-queued before all the other streams
				// with the same priority.
				assert_eq!(stream_ids, vec![id_a, id_a, id_a, id_b, id_b, id_b, id_c, id_c, id_c]);
			}
		}
	}

	#[test]
	fn unfair_priority_bump() {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_bidi: 3u32.into(),
			initial_max_data: 300u32.into(),
			initial_max_stream_data_bidi_remote: 300u32.into(),
			..TransportParameters::default()
		});

		let mut pending = Retransmits::default();
		let mut streams = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		};

		// a, and b have the same priority, c has higher priority
		let id_a = streams.open(Dir::Bi, Default::default()).unwrap();
		let id_b = streams.open(Dir::Bi, Default::default()).unwrap();
		let id_c = streams.open(Dir::Bi, Default::default()).unwrap();

		let mut stream_a = send::Stream {
			id: id_a,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		stream_a.write(&mut &[b'a'; 100][..]).unwrap();

		let mut stream_b = send::Stream {
			id: id_b,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		stream_b.write(&mut &[b'b'; 100][..]).unwrap();

		let mut metas = vec![];
		let mut buf = Vec::with_capacity(1024);

		// Write the first chunk of stream_a
		let buf_len = buf.len();
		let meta = written(&mut server, &mut buf, buf_len..buf_len + 40, false);
		assert!(!meta.is_empty());
		metas.extend(meta);

		// Queue stream_c which has higher priority
		let mut stream_c = send::Stream {
			id: id_c,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		stream_c.set_priority(1).unwrap();
		stream_c.write(&mut &[b'b'; 100][..]).unwrap();

		// loop until all the streams are written
		loop {
			let buf_len = buf.len();
			let meta = written(&mut server, &mut buf, buf_len..buf_len + 40, false);
			if meta.is_empty() {
				break;
			}
			metas.extend(meta);
		}

		assert!(!server.can_send_stream_data());
		assert_eq!(server.pending.len(), 0);

		let stream_ids = metas.iter().map(|m| m.id).collect::<Vec<_>>();
		assert_eq!(
			stream_ids,
			// stream_c bumps stream_b but doesn't bump stream_a which had already been partly
			// written out
			vec![id_a, id_a, id_a, id_c, id_c, id_c, id_b, id_b, id_b]
		);
	}

	#[test]
	fn stop_finished() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		// Server finishes stream
		let _ = client
			.received(
				frame::Stream {
					id,
					offset: 0,
					fin: true,
					data: Bytes::from_static(&[0; 32]),
				},
				&mut Retransmits::default(),
			)
			.unwrap();
		let mut pending = Retransmits::default();
		let mut stream = recv::Stream {
			id,
			state: &mut client,
			pending: &mut pending,
		};
		stream.stop(0u32.into()).unwrap();
		client.stop_sending_acked(id);
		assert!(client.recv.get_mut(&id).is_none(), "stream is freed");
	}

	// Verify that a stream that's been reset doesn't cause the appearance of pending data
	#[test]
	fn reset_stream_cannot_send() {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 1u32.into(),
			initial_max_data: 42u32.into(),
			initial_max_stream_data_uni: 42u32.into(),
			..TransportParameters::default()
		});
		let mut pending = Retransmits::default();
		let mut streams = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		};

		let id = streams.open(Dir::Uni, Default::default()).unwrap();
		let mut stream = send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		stream.write(&mut &b"hello"[..]).unwrap();
		stream.reset(0u32.into()).unwrap();

		assert_eq!(pending.reset_stream, [(id, 0)].into());
		assert!(!server.can_send_stream_data());
	}

	#[test]
	fn stream_limit_fixed() {
		let mut client = make(Side::Client);
		// Open streams 0-127
		assert_eq!(
			client.received(
				frame::Stream {
					id: StreamId::new(Side::Server, Dir::Uni, 127),
					offset: 0,
					fin: true,
					data: Bytes::from_static(&[]),
				},
				&mut Retransmits::default()
			),
			Ok(false)
		);
		// Try to open stream 128, exceeding limit
		assert_eq!(
			client
				.received(
					frame::Stream {
						id: StreamId::new(Side::Server, Dir::Uni, 128),
						offset: 0,
						fin: true,
						data: Bytes::from_static(&[]),
					},
					&mut Retransmits::default()
				)
				.unwrap_err()
				.code,
			TransportErrorCode::STREAM_LIMIT_ERROR
		);

		// Free stream 127
		let mut pending = Retransmits::default();
		let mut stream = recv::Stream {
			id: StreamId::new(Side::Server, Dir::Uni, 127),
			state: &mut client,
			pending: &mut pending,
		};
		stream.stop(0u32.into()).unwrap();
		announce_max_streams(&mut client);

		// Open stream 128
		assert_eq!(
			client.received(
				frame::Stream {
					id: StreamId::new(Side::Server, Dir::Uni, 128),
					offset: 0,
					fin: true,
					data: Bytes::from_static(&[]),
				},
				&mut Retransmits::default()
			),
			Ok(false)
		);
	}

	#[test]
	fn stream_limit_grows() {
		let mut client = make(Side::Client);
		// Open streams 0-127
		assert_eq!(
			client.received(
				frame::Stream {
					id: StreamId::new(Side::Server, Dir::Uni, 127),
					offset: 0,
					fin: true,
					data: Bytes::from_static(&[]),
				},
				&mut Retransmits::default()
			),
			Ok(false)
		);
		// Try to open stream 128, exceeding limit
		assert_eq!(
			client
				.received(
					frame::Stream {
						id: StreamId::new(Side::Server, Dir::Uni, 128),
						offset: 0,
						fin: true,
						data: Bytes::from_static(&[]),
					},
					&mut Retransmits::default()
				)
				.unwrap_err()
				.code,
			TransportErrorCode::STREAM_LIMIT_ERROR
		);

		// Relax limit by one
		client.set_max_concurrent(Dir::Uni, 129u32.into());
		announce_max_streams(&mut client);

		// Open stream 128
		assert_eq!(
			client.received(
				frame::Stream {
					id: StreamId::new(Side::Server, Dir::Uni, 128),
					offset: 0,
					fin: true,
					data: Bytes::from_static(&[]),
				},
				&mut Retransmits::default()
			),
			Ok(false)
		);
	}

	#[test]
	fn stream_limit_shrinks() {
		let mut client = make(Side::Client);
		// Open streams 0-127
		assert_eq!(
			client.received(
				frame::Stream {
					id: StreamId::new(Side::Server, Dir::Uni, 127),
					offset: 0,
					fin: true,
					data: Bytes::from_static(&[]),
				},
				&mut Retransmits::default()
			),
			Ok(false)
		);

		// Tighten limit by one
		client.set_max_concurrent(Dir::Uni, 127u32.into());

		// Free stream 127
		let mut pending = Retransmits::default();
		let mut stream = recv::Stream {
			id: StreamId::new(Side::Server, Dir::Uni, 127),
			state: &mut client,
			pending: &mut pending,
		};
		stream.stop(0u32.into()).unwrap();

		// Try to open stream 128, still exceeding limit
		assert_eq!(
			client
				.received(
					frame::Stream {
						id: StreamId::new(Side::Server, Dir::Uni, 128),
						offset: 0,
						fin: true,
						data: Bytes::from_static(&[]),
					},
					&mut Retransmits::default()
				)
				.unwrap_err()
				.code,
			TransportErrorCode::STREAM_LIMIT_ERROR
		);

		// Free stream 126
		assert_eq!(
			client.received_reset(
				frame::ResetStream {
					id: StreamId::new(Side::Server, Dir::Uni, 126),
					error_code: 0u32.into(),
					final_offset: 0u32.into(),
					reliable_size: None,
				},
				&mut Retransmits::default()
			),
			Ok(false)
		);
		let mut pending = Retransmits::default();
		let mut stream = recv::Stream {
			id: StreamId::new(Side::Server, Dir::Uni, 126),
			state: &mut client,
			pending: &mut pending,
		};
		stream.stop(0u32.into()).unwrap();
		announce_max_streams(&mut client);

		// Open stream 128
		assert_eq!(
			client.received(
				frame::Stream {
					id: StreamId::new(Side::Server, Dir::Uni, 128),
					offset: 0,
					fin: true,
					data: Bytes::from_static(&[]),
				},
				&mut Retransmits::default()
			),
			Ok(false)
		);
	}

	#[test]
	fn remote_stream_capacity() {
		let mut client = make(Side::Client);
		for _ in 0..2 {
			client.set_max_concurrent(Dir::Uni, 200u32.into());
			client.set_max_concurrent(Dir::Bi, 201u32.into());
			assert_eq!(client.max_remote[Dir::Uni as usize], 200);
			assert_eq!(client.max_remote[Dir::Bi as usize], 201);
			assert_eq!(client.allocated_remote_count[Dir::Uni as usize], 200);
			assert_eq!(client.allocated_remote_count[Dir::Bi as usize], 201);
			// Slots are allocated lazily, so no stream exists yet
			assert!(client.recv.is_empty());
			assert!(client.send.is_empty());
		}
	}

	#[test]
	fn lazy_remote_allocation_starts_empty() {
		let client = StreamsState::new(
			Side::Client,
			10_000u32.into(),
			10_000u32.into(),
			1024 * 1024,
			(1024 * 1024u32).into(),
			(1024 * 1024u32).into(),
		);
		assert!(client.recv.is_empty());
		assert!(client.send.is_empty());
		assert_eq!(client.recv.capacity(), 0);
		assert_eq!(client.send.capacity(), 0);
	}

	#[test]
	fn out_of_order_implicit_open() {
		// Receiving index 5 implicitly opens 0..=4, so a later frame for 3 must still work
		let mut client = make(Side::Client);
		assert_eq!(
			client.received(
				frame::Stream {
					id: StreamId::new(Side::Server, Dir::Uni, 5),
					offset: 0,
					fin: true,
					data: Bytes::from_static(&[0; 8]),
				},
				&mut Retransmits::default()
			),
			Ok(false)
		);
		assert_eq!(client.next_remote[Dir::Uni as usize], 6);
		assert_eq!(
			client.received(
				frame::Stream {
					id: StreamId::new(Side::Server, Dir::Uni, 3),
					offset: 0,
					fin: true,
					data: Bytes::from_static(&[0; 4]),
				},
				&mut Retransmits::default()
			),
			Ok(false)
		);
		let id = StreamId::new(Side::Server, Dir::Uni, 3);
		let mut pending = Retransmits::default();
		let mut recv = recv::Stream {
			id,
			state: &mut client,
			pending: &mut pending,
		};
		let mut chunks = recv.test_reader();
		assert_eq!(chunks.next(4).unwrap().unwrap().len(), 4);
	}

	/// One frame at the far end of a huge grant allocates one slot, not the whole window, and the
	/// streams it skipped stay open: each works on its first frame or when the application accepts it.
	#[test]
	fn sparse_stream_id_allocates_one_slot() {
		for dir in Dir::iter() {
			let cap = VarInt::from_u64(MAX_STREAM_COUNT).unwrap();
			let mut server = StreamsState::new(Side::Server, cap, cap, 1024 * 1024, VarInt::MAX, VarInt::MAX);
			let far = StreamId::new(Side::Client, dir, MAX_STREAM_COUNT - 1);
			data(&mut server, far, 0, 1, true);
			assert_eq!(server.recv.len(), 1);
			assert_eq!(server.send.len(), (dir == Dir::Bi) as usize);

			let early = StreamId::new(Side::Client, dir, 7);
			assert_eq!(server.rx_offset(early), Some(0));
			data(&mut server, early, 0, 3, false);
			assert_eq!(server.recv.len(), 2);
			assert_eq!(server.rx_offset(early), Some(3));

			// The application meets the skipped streams in order, each getting its slot as it does.
			for index in 0..3 {
				let id = StreamId::new(Side::Client, dir, index);
				assert_eq!(
					Streams::new(&mut server, &mut Retransmits::default(), false).accept(dir),
					Some(id)
				);
				assert!(server.recv.contains_key(&id));
				assert_eq!(server.send.contains_key(&id), dir == Dir::Bi);
			}
			assert_eq!(server.recv.len(), 5);
		}
	}

	/// A quiesce counts an unaccepted stream the peer only touched by `STOP_SENDING` as open without
	/// allocating its receive state, and so a stream it skipped.
	#[test]
	fn quiesce_leaves_untouched_streams_slotless() {
		let mut server = make(Side::Server);
		let mut pending = Retransmits::default();
		let keep = FxHashSet::default();
		assert!(!server.quiesce(&mut pending, 0u32.into(), &keep));

		let stopped = StreamId::new(Side::Client, Dir::Bi, 0);
		server
			.received_stop_sending(stopped, 0u32.into(), &mut Retransmits::default())
			.unwrap();
		assert_eq!(server.recv.len(), 1);
		assert!(server.quiesce(&mut pending, 0u32.into(), &keep));
		assert!(
			server.recv.values().all(Option::is_none),
			"a quiesce allocated receive state"
		);
		assert!(pending.stop_sending.is_empty());

		let mut server = make(Side::Server);
		data(&mut server, StreamId::new(Side::Client, Dir::Uni, 1), 0, 1, true);
		assert!(server.quiesce(&mut pending, 0u32.into(), &keep));
	}

	#[test]
	fn frame_for_closed_stream_is_dropped() {
		// Below the frontier, absence from the map means closed
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		assert_eq!(
			client.received(
				frame::Stream {
					id,
					offset: 0,
					fin: true,
					data: Bytes::from_static(&[0; 4]),
				},
				&mut Retransmits::default()
			),
			Ok(false)
		);
		// Drain the stream so it's fully freed
		let mut pending = Retransmits::default();
		let mut recv = recv::Stream {
			id,
			state: &mut client,
			pending: &mut pending,
		};
		let mut chunks = recv.test_reader();
		assert_eq!(chunks.next(4).unwrap().unwrap().len(), 4);
		assert!(chunks.next(4).unwrap().is_none());

		assert!(!client.recv.contains_key(&id));

		// A stray retransmit must not resurrect the stream
		assert_eq!(
			client.received(
				frame::Stream {
					id,
					offset: 0,
					fin: true,
					data: Bytes::from_static(&[0; 4]),
				},
				&mut Retransmits::default()
			),
			Ok(false)
		);
		assert!(!client.recv.contains_key(&id));
	}

	#[test]
	fn churn_keeps_maps_bounded() {
		// Opening and closing many streams must not accumulate state
		let mut client = make(Side::Client);
		const N: u64 = 5_000;
		for i in 0..N {
			// Give ourselves room as we churn through ids
			client.set_max_concurrent(Dir::Uni, (i + 200).try_into().unwrap());
			announce_max_streams(&mut client);
			let id = StreamId::new(Side::Server, Dir::Uni, i);
			assert_eq!(
				client.received(
					frame::Stream {
						id,
						offset: 0,
						fin: true,
						data: Bytes::from_static(&[0; 1]),
					},
					&mut Retransmits::default()
				),
				Ok(false)
			);
			let mut pending = Retransmits::default();
			let mut recv = recv::Stream {
				id,
				state: &mut client,
				pending: &mut pending,
			};
			let mut chunks = recv.test_reader();
			let _ = chunks.next(1).unwrap();
			assert!(chunks.next(1).unwrap().is_none());
		}
		assert_eq!(client.recv.len(), 0);
		assert_eq!(client.send.len(), 0);
	}

	#[test]
	fn expand_receive_window() {
		let mut server = make(Side::Server);
		let new_receive_window = 2 * server.receive_window as u32;
		let expanded = server.set_receive_window(new_receive_window.into());
		assert!(expanded);
		assert_eq!(server.receive_window, new_receive_window as u64);
		assert_eq!(server.local_max_data, new_receive_window as u64);
		assert_eq!(server.receive_window_shrink_debt, 0);
		let prev_local_max_data = server.local_max_data;

		// credit, expecting all of them added to local_max_data
		let credits = 1024u64;
		let should_transmit = server.add_read_credits(credits);
		assert_eq!(server.receive_window_shrink_debt, 0);
		assert_eq!(server.local_max_data, prev_local_max_data + credits);
		assert!(should_transmit);
	}

	/// A stream may still hold credit granted under a larger window, so the bound reported to
	/// the application never falls when the window shrinks.
	#[test]
	fn stream_receive_window_reports_its_peak() {
		let mut server = make(Side::Server);
		let initial = server.peak_stream_receive_window();
		server.set_stream_receive_window(initial * 4);
		server.set_stream_receive_window(initial / 2);
		assert_eq!(server.peak_stream_receive_window(), initial * 4);
	}

	#[test]
	fn shrink_receive_window() {
		let mut server = make(Side::Server);
		let new_receive_window = server.receive_window as u32 / 2;
		let prev_local_max_data = server.local_max_data;

		// shrink the receive_winbow, local_max_data is not expected to be changed
		let shrink_diff = server.receive_window - new_receive_window as u64;
		let expanded = server.set_receive_window(new_receive_window.into());
		assert!(!expanded);
		assert_eq!(server.receive_window, new_receive_window as u64);
		assert_eq!(server.local_max_data, prev_local_max_data);
		assert_eq!(server.receive_window_shrink_debt, shrink_diff);
		let prev_local_max_data = server.local_max_data;

		// credit twice, local_max_data does not change as it is absorbed by receive_window_shrink_debt
		let credits = 1024u64;
		for _ in 0..2 {
			let expected_receive_window_shrink_debt = server.receive_window_shrink_debt - credits;
			let should_transmit = server.add_read_credits(credits);
			assert_eq!(server.receive_window_shrink_debt, expected_receive_window_shrink_debt);
			assert_eq!(server.local_max_data, prev_local_max_data);
			assert!(!should_transmit);
		}

		// credit again which exceeds all remaining expected_receive_window_shrink_debt
		let credits = 1024 * 512;
		let prev_local_max_data = server.local_max_data;
		let expected_local_max_data = server.local_max_data + (credits - server.receive_window_shrink_debt);
		let _should_transmit = server.add_read_credits(credits);
		assert_eq!(server.receive_window_shrink_debt, 0);
		assert_eq!(server.local_max_data, expected_local_max_data);
		assert!(server.local_max_data > prev_local_max_data);

		// credit again, all should be added to local_max_data
		let credits = 1024 * 512;
		let expected_local_max_data = server.local_max_data + credits;
		let should_transmit = server.add_read_credits(credits);
		assert_eq!(server.receive_window_shrink_debt, 0);
		assert_eq!(server.local_max_data, expected_local_max_data);
		assert!(should_transmit);
	}

	#[test]
	fn expand_send_window() {
		let mut server = make(Side::Server);

		let initial_send_window = server.send_window;
		let larger_send_window = initial_send_window * 2;

		// Set `initial_max_data` larger than `send_window` so we're limited by local flow control
		let open = Counter::new();
		server.waits.register_open(Dir::Uni, &open);
		server.set_params(&TransportParameters {
			initial_max_data: VarInt::MAX,
			initial_max_stream_data_uni: VarInt::MAX,
			initial_max_streams_uni: VarInt::from_u32(100),
			..TransportParameters::default()
		});

		assert_eq!(server.write_limit(), initial_send_window);
		assert_eq!(open.wakes(), 0, "no open was refused");

		let mut retransmits = Retransmits::default();

		let stream_id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.expect("should be able to open a stream");

		let mut stream = send::Stream {
			id: stream_id,
			state: &mut server,
			pending: &mut retransmits,
			closed: false,
		};

		// Check that the stream accepts `initial_send_window` bytes
		let initial_send_len = initial_send_window as usize;
		let data = vec![0xFFu8; initial_send_len];

		assert_eq!(stream.write(&mut &data[..]), Ok(initial_send_len));

		// Try to write the same data again, observe that it's blocked
		let writer = Counter::new();
		assert!(stream.poll_write(&writer, &mut &data[..]).is_pending());

		// Check that the writer wakes after increasing the send window
		stream.state.set_send_window(larger_send_window);
		assert_eq!(writer.wakes(), 1);

		// Check that the stream accepts the exact same amount of data again
		assert_eq!(stream.write(&mut &data[..]), Ok(initial_send_len));
		assert!(stream.poll_write(&writer, &mut &data[..]).is_pending());

		assert_eq!(writer.wakes(), 1);

		// Ack the data
		stream.state.received_ack_of(
			frame::StreamMeta {
				id: stream_id,
				offsets: 0..larger_send_window,
				fin: false,
			},
			&mut Retransmits::default(),
		);
		stream.state.end_ack_batch();

		assert_eq!(writer.wakes(), 2);

		// Check that our full send window is available again
		assert_eq!(stream.write(&mut &data[..]), Ok(initial_send_len));
		assert_eq!(stream.write(&mut &data[..]), Ok(initial_send_len));
		assert_eq!(stream.try_write(&mut &data[..]), Poll::Pending);
	}

	#[test]
	fn shrink_send_window() {
		let mut server = make(Side::Server);

		let initial_send_window = server.send_window;
		let smaller_send_window = server.send_window / 2;

		// Set `initial_max_data` larger than `send_window` so we're limited by local flow control
		let open = Counter::new();
		server.waits.register_open(Dir::Uni, &open);
		server.set_params(&TransportParameters {
			initial_max_data: VarInt::MAX,
			initial_max_stream_data_uni: VarInt::MAX,
			initial_max_streams_uni: VarInt::from_u32(100),
			..TransportParameters::default()
		});

		assert_eq!(server.write_limit(), initial_send_window);
		assert_eq!(open.wakes(), 0, "no open was refused");

		let mut retransmits = Retransmits::default();

		let stream_id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.expect("should be able to open a stream");

		let mut stream = send::Stream {
			id: stream_id,
			state: &mut server,
			pending: &mut retransmits,
			closed: false,
		};

		let initial_send_len = initial_send_window as usize;

		let data = vec![0xFFu8; initial_send_len];

		// Assert that the full send window is accepted
		assert_eq!(stream.write(&mut &data[..]), Ok(initial_send_len));
		let writer = Counter::new();
		assert!(stream.poll_write(&writer, &mut &data[..]).is_pending());

		assert_eq!(stream.state.write_limit(), 0);
		assert_eq!(writer.wakes(), 0);

		// Shrink our send window, assert that it's still not writable
		stream.state.set_send_window(smaller_send_window);
		assert_eq!(stream.state.write_limit(), 0);
		assert_eq!(writer.wakes(), 0);

		// Assert that data is still not accepted
		assert_eq!(stream.try_write(&mut &data[..]), Poll::Pending);

		// Ack some data, assert that writes are still not accepted due to outstanding sends
		stream.state.received_ack_of(
			frame::StreamMeta {
				id: stream_id,
				offsets: 0..smaller_send_window,
				fin: false,
			},
			&mut Retransmits::default(),
		);
		stream.state.end_ack_batch();

		assert_eq!(stream.try_write(&mut &data[..]), Poll::Pending);

		// Ack the rest of the data
		stream.state.received_ack_of(
			frame::StreamMeta {
				id: stream_id,
				offsets: smaller_send_window..initial_send_window,
				fin: false,
			},
			&mut Retransmits::default(),
		);
		stream.state.end_ack_batch();

		// This should wake the writer
		assert_eq!(writer.wakes(), 1);
		assert_eq!(stream.state.write_limit(), smaller_send_window);

		// Assert that only `smaller_send_window` bytes are accepted
		assert_eq!(stream.write(&mut &data[..]), Ok(smaller_send_window as usize));
		assert_eq!(stream.try_write(&mut &data[..]), Poll::Pending);
	}

	#[test]
	fn max_stream_data_over_stream_limit() {
		let mut server = make(Side::Server);
		// The limit is 128 streams, so the client may open the streams 0 to 127.
		let id = StreamId::new(Side::Client, Dir::Bi, 1 << 40);
		let result = server.received_max_stream_data(id, 1, &mut Retransmits::default());
		assert_eq!(
			result.map_err(|e| e.code),
			Err(TransportErrorCode::STREAM_LIMIT_ERROR),
			"next_remote is now {}",
			server.next_remote[Dir::Bi as usize]
		);
	}

	fn reset_at(id: StreamId, error_code: u32, final_offset: u32, reliable_size: Option<u32>) -> frame::ResetStream {
		frame::ResetStream {
			id,
			error_code: error_code.into(),
			final_offset: final_offset.into(),
			reliable_size: reliable_size.map(VarInt::from_u32),
		}
	}

	fn receive(state: &mut StreamsState, id: StreamId, data: Range<u64>) {
		let len = (data.end - data.start) as usize;
		let _ = state
			.received(
				frame::Stream {
					id,
					offset: data.start,
					fin: false,
					data: Bytes::from(vec![0; len]),
				},
				&mut Retransmits::default(),
			)
			.unwrap();
	}

	/// Read everything readable, returning the byte count and the reset's code, or pending
	/// while the bytes a reset still delivers are in flight
	fn drain(state: &mut StreamsState, id: StreamId) -> (u64, Poll<VarInt>) {
		let mut pending = Retransmits::default();
		let mut recv = recv::Stream {
			id,
			state,
			pending: &mut pending,
		};
		let mut chunks = recv.test_reader();
		let mut read = 0;
		let end = loop {
			match chunks.try_next(usize::MAX) {
				Poll::Ready(Ok(Some(chunk))) => read += chunk.len() as u64,
				Poll::Ready(Ok(None)) => panic!("reset stream finished"),
				Poll::Ready(Err(e)) => break Poll::Ready(e),
				Poll::Pending => break Poll::Pending,
			}
		};

		let end = end.map(|err| {
			let recv::Error::Reset(code) = err else {
				panic!("read failed: {err}");
			};
			// The read that reached the reset freed the stream.
			assert_eq!(recv.received_reset(), Err(recv::Error::Closed));
			code
		});
		(read, end)
	}

	#[test]
	fn reset_at_credits_abandoned_data() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		let initial_max = client.local_max_data;
		receive(&mut client, id, 0..4);

		// Everything past the Reliable Size is credited at once
		let _ = client
			.received_reset(reset_at(id, 7, 100, Some(10)), &mut Retransmits::default())
			.unwrap();
		assert_eq!(client.data_recvd, 100);
		assert_eq!(client.local_max_data - initial_max, 90);

		// Data past the Reliable Size is dropped without counting twice
		receive(&mut client, id, 4..20);
		assert_eq!(client.data_recvd, 100);
		assert_eq!(drain(&mut client, id), (10, Poll::Ready(7u32.into())));
		assert_eq!(client.local_max_data - initial_max, 100);
	}

	#[test]
	fn reset_at_withholds_error_until_prefix_arrives() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		let initial_max = client.local_max_data;
		let _ = client
			.received_reset(reset_at(id, 7, 20, Some(10)), &mut Retransmits::default())
			.unwrap();
		receive(&mut client, id, 4..20);
		assert_eq!(drain(&mut client, id), (0, Poll::Pending));
		receive(&mut client, id, 0..4);
		assert_eq!(drain(&mut client, id), (10, Poll::Ready(7u32.into())));
		assert_eq!(client.local_max_data - initial_max, 20);
	}

	#[test]
	fn observing_reset_preserves_the_unread_reliable_prefix() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		receive(&mut client, id, 0..10);
		let _ = client
			.received_reset(reset_at(id, 7, 20, Some(10)), &mut Retransmits::default())
			.unwrap();
		let mut pending = Retransmits::default();
		let mut stream = recv(&mut client, &mut pending, id);
		let mut lease = stream.lease(1).unwrap();
		lease.advance(3);
		stream.release(lease);
		// Observed at once, and again, without taking the rest of the prefix.
		assert_eq!(
			stream.poll_received_reset(&kio::Waiter::noop()),
			Poll::Ready(Ok(7u32.into()))
		);
		assert_eq!(stream.received_reset(), Ok(Some(7u32.into())));
		assert_eq!(drain(&mut client, id), (7, Poll::Ready(7u32.into())));
	}

	#[test]
	fn reset_at_shrinks_reliable_size() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		let initial_max = client.local_max_data;
		let _ = client
			.received_reset(reset_at(id, 7, 20, Some(10)), &mut Retransmits::default())
			.unwrap();
		let _ = client
			.received_reset(reset_at(id, 7, 20, Some(4)), &mut Retransmits::default())
			.unwrap();
		assert_eq!(client.local_max_data - initial_max, 16);
		// A reordered, larger Reliable Size is ignored
		assert_eq!(
			client.received_reset(reset_at(id, 7, 20, Some(8)), &mut Retransmits::default()),
			Ok(false)
		);
		assert_eq!(client.local_max_data - initial_max, 16);
		receive(&mut client, id, 0..20);
		assert_eq!(drain(&mut client, id), (4, Poll::Ready(7u32.into())));
		assert_eq!(client.local_max_data - initial_max, 20);
	}

	/// A RESET_STREAM after a RESET_STREAM_AT abandons the prefix too.
	#[test]
	fn reset_after_reset_at() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		let initial_max = client.local_max_data;
		receive(&mut client, id, 0..2);
		let _ = client
			.received_reset(reset_at(id, 7, 20, Some(10)), &mut Retransmits::default())
			.unwrap();
		let _ = client
			.received_reset(reset_at(id, 7, 20, None), &mut Retransmits::default())
			.unwrap();
		assert_eq!(drain(&mut client, id), (0, Poll::Ready(7u32.into())));
		assert_eq!(client.local_max_data - initial_max, 20);
	}

	#[test]
	fn reset_at_error_code_change() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		let _ = client
			.received_reset(reset_at(id, 7, 20, Some(10)), &mut Retransmits::default())
			.unwrap();
		assert_eq!(
			client
				.received_reset(reset_at(id, 8, 20, Some(4)), &mut Retransmits::default())
				.map_err(|e| e.code),
			Err(TransportErrorCode::STREAM_STATE_ERROR)
		);
	}

	#[test]
	fn reset_at_final_size_change() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		let _ = client
			.received_reset(reset_at(id, 7, 20, Some(10)), &mut Retransmits::default())
			.unwrap();
		assert_eq!(
			client
				.received_reset(reset_at(id, 7, 21, Some(4)), &mut Retransmits::default())
				.map_err(|e| e.code),
			Err(TransportErrorCode::FINAL_SIZE_ERROR)
		);
		let mut client = make(Side::Client);
		let _ = client
			.received_reset(reset_at(id, 7, 20, Some(10)), &mut Retransmits::default())
			.unwrap();
		assert_eq!(
			client
				.received(
					frame::Stream {
						id,
						offset: 20,
						fin: false,
						data: Bytes::from_static(&[0]),
					},
					&mut Retransmits::default()
				)
				.map_err(|e| e.code),
			Err(TransportErrorCode::FINAL_SIZE_ERROR)
		);
	}

	/// Stopping a reset stream only credits what the reset still owed, rather than crediting the
	/// unread data a second time.
	#[test]
	fn stop_after_reset_credits_once() {
		for reliable_size in [None, Some(15)] {
			let mut client = make(Side::Client);
			let id = StreamId::new(Side::Server, Dir::Uni, 0);
			let initial_max = client.local_max_data;
			receive(&mut client, id, 0..10);
			let _ = client
				.received_reset(reset_at(id, 7, 20, reliable_size), &mut Retransmits::default())
				.unwrap();
			let mut pending = Retransmits::default();
			recv::Stream {
				id,
				state: &mut client,
				pending: &mut pending,
			}
			.stop(0u32.into())
			.unwrap();
			assert_eq!(client.local_max_data - initial_max, 20, "{reliable_size:?}");
		}
	}

	fn reset_at_server() -> StreamsState {
		server_with_reset_stream_at(true)
	}

	fn server_with_reset_stream_at(reset_stream_at: bool) -> StreamsState {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 1u32.into(),
			initial_max_data: 42u32.into(),
			initial_max_stream_data_uni: 42u32.into(),
			reset_stream_at,
			..TransportParameters::default()
		});
		server
	}

	#[test]
	fn plain_reset_at_releases_prefix_immediately() {
		let mut server = server_with_reset_stream_at(false);
		let mut pending = Retransmits::default();
		let id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.unwrap();
		let mut stream = send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		stream.write(&mut &b"hello world"[..]).unwrap();
		let mut buf = Vec::new();
		let sent = written(stream.state, &mut buf, 0..100, true);
		stream.reset_at(stream.offset().rewind(4), 7u32.into()).unwrap();
		assert_eq!(server.buffered_data, 0);
		assert_eq!(pending.reset_stream, [(id, 0)].into());

		// Loss cannot put the abandoned prefix back on the schedule.
		server.retransmit(sent[0].clone());
		assert!(!server.can_send_stream_data());

		// The plain RESET_STREAM still names the full final size
		let send = server.send[&id].as_ref().unwrap();
		let frame = send.reset_frame(id, false).unwrap();
		assert_eq!(frame.reliable_size, None);
		assert_eq!(frame.final_offset, VarInt(11));

		// The stream goes once the reset is acknowledged
		server.reset_acked(id, 0, &mut Retransmits::default());
		assert_eq!(server.send_streams, 0);
	}

	/// A late acknowledgement of a RESET_STREAM_AT that STOP_SENDING has since shrunk leaves the
	/// stream for its zero-sized replacement, which must still be retransmitted until acknowledged.
	#[test]
	fn stale_reset_ack_keeps_shrunk_reset() {
		let mut server = reset_at_server();
		let mut pending = Retransmits::default();
		let id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.unwrap();
		let mut stream = send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		stream.write(&mut &b"hello world"[..]).unwrap();
		stream.reset_at(stream.offset().rewind(4), 7u32.into()).unwrap();
		assert_eq!(pending.reset_stream, [(id, 4)].into());
		assert_eq!(
			server.received_stop_sending(id, 9u32.into(), &mut Retransmits::default()),
			Ok(Some(0))
		);

		server.reset_acked(id, 4, &mut Retransmits::default());
		assert_eq!(server.send_streams, 1);
		assert!(!pending.is_empty(&server));
		server.reset_acked(id, 0, &mut pending);
		assert_eq!(server.send_streams, 0);
		assert!(pending.is_empty(&server), "a freed stream has no reset to send");

		// The shrunk RESET_STREAM_AT is declared lost after its replacement freed the stream
		let mut lost = ThinRetransmits::default();
		lost.get_or_create().reset_stream.insert(id, 4);
		assert!(
			!pending.requeue(lost, &server),
			"a stale reset must not demand a packet"
		);
		assert!(pending.is_empty(&server));
	}

	/// A RESET_STREAM_AT acknowledged before STOP_SENDING shrinks it no longer counts, so a late
	/// acknowledgement of its prefix leaves the stream for the zero-sized replacement.
	#[test]
	fn acked_reset_shrunk_waits_for_replacement() {
		let mut server = reset_at_server();
		let mut pending = Retransmits::default();
		let id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.unwrap();
		let mut stream = send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		stream.write(&mut &b"hello world"[..]).unwrap();
		let mut buf = Vec::new();
		let sent = written(stream.state, &mut buf, 0..100, true);
		stream.reset_at(stream.offset().rewind(4), 7u32.into()).unwrap();

		server.reset_acked(id, 4, &mut Retransmits::default());
		assert_eq!(
			server.received_stop_sending(id, 9u32.into(), &mut Retransmits::default()),
			Ok(Some(0))
		);
		assert_eq!(
			server.received_ack_of(sent[0].clone(), &mut Retransmits::default()),
			None
		);
		assert_eq!(server.send_streams, 1);
		server.reset_acked(id, 0, &mut Retransmits::default());
		assert_eq!(server.send_streams, 0);
	}

	/// A Reliable Size past the Final Size is a FRAME_ENCODING_ERROR.
	#[test]
	fn reset_at_beyond_final_size() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		let err = client
			.received_reset(reset_at(id, 7, 9, Some(10)), &mut Retransmits::default())
			.unwrap_err();
		assert_eq!(err.code, TransportErrorCode::FRAME_ENCODING_ERROR);
	}

	/// A peer that asks us to stop sending will not read the prefix a reset still delivers, so
	/// only a RESET_STREAM_AT needs a zero-sized replacement.
	#[test]
	fn stop_sending_abandons_reliable_prefix() {
		for reset_stream_at in [false, true] {
			let mut server = server_with_reset_stream_at(reset_stream_at);
			let mut pending = Retransmits::default();
			let id = Streams {
				state: &mut server,
				pending: &mut Retransmits::default(),
				closed: false,
			}
			.open(Dir::Uni, Default::default())
			.unwrap();
			let mut stream = send::Stream {
				id,
				state: &mut server,
				pending: &mut pending,
				closed: false,
			};
			stream.write(&mut &b"hello world"[..]).unwrap();
			stream.reset_at(stream.offset().rewind(4), 7u32.into()).unwrap();
			assert_eq!(pending.reset_stream, [(id, if reset_stream_at { 4 } else { 0 })].into());

			assert_eq!(
				server.received_stop_sending(id, 9u32.into(), &mut Retransmits::default()),
				Ok(reset_stream_at.then_some(0))
			);
			assert_eq!(server.buffered_data, 0);
			assert!(!server.can_send_stream_data());
			let send = server.send[&id].as_ref().unwrap();
			assert!(send.pending.is_fully_acked());
			let frame = send.reset_frame(id, reset_stream_at).unwrap();
			assert_eq!(frame.reliable_size, None);
			assert_eq!(frame.final_offset, VarInt(11));
			// Abandoned once, so a repeated STOP_SENDING sends nothing more
			assert_eq!(
				server.received_stop_sending(id, 9u32.into(), &mut Retransmits::default()),
				Ok(None)
			);
		}
	}

	#[test]
	fn negotiated_reset_at_retransmits_only_the_prefix() {
		let mut server = reset_at_server();
		let mut pending = Retransmits::default();
		let id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.unwrap();
		let mut stream = send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		stream.write(&mut &b"hello world"[..]).unwrap();
		let mut buf = Vec::new();
		let sent = written(stream.state, &mut buf, 0..100, true);
		assert_eq!(sent[0].offsets, 0..11);
		stream.reset_at(stream.offset().rewind(4), 7u32.into()).unwrap();
		// Nobody was refused an open, so the stream credit freed below wakes nobody
		let open = Counter::new();
		server.waits.register_open(Dir::Uni, &open);
		assert_eq!(server.buffered_data, 4);

		// Only the lost prefix is retransmitted, without the FIN of a stream that was never finished
		server.retransmit(sent[0].clone());
		buf.clear();
		let resent = written(&mut server, &mut buf, 0..100, true);
		assert_eq!(resent.len(), 1);
		assert_eq!(resent[0].offsets, 0..4);
		assert!(!resent[0].fin);
		assert!(!server.can_send_stream_data());

		// The stream lingers until both the reset and the prefix are acknowledged
		server.reset_acked(id, 4, &mut Retransmits::default());
		assert_eq!(server.send_streams, 1);
		server.received_ack_of(resent[0].clone(), &mut Retransmits::default());
		assert_eq!(server.send_streams, 0);
		assert_eq!(server.buffered_data, 0);
		assert_eq!(open.wakes(), 0);
	}

	/// Data acknowledged before a reset truncated it stays acknowledged while the reset lingers
	#[test]
	fn acked_survives_reset_at_truncation() {
		let mut server = reset_at_server();
		let mut pending = Retransmits::default();
		let id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.unwrap();
		let mut stream = send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		stream.write(&mut &b"hello world"[..]).unwrap();
		let end = stream.offset();
		let mut buf = Vec::new();
		let sent = written(stream.state, &mut buf, 0..100, true);
		stream
			.state
			.received_ack_of(sent[0].clone(), &mut Retransmits::default());
		assert_eq!(stream.acked(end), Ok(true));

		stream.reset_at(end.rewind(4), 7u32.into()).unwrap();
		assert_eq!(stream.state.send_streams, 1, "the reset is not acknowledged yet");
		assert_eq!(stream.acked(end), Ok(true));
	}

	/// An empty write queues no STREAM frame and never blocks on flow control
	#[test]
	fn empty_write_queues_nothing() {
		let mut server = make(Side::Server);
		server.set_params(&TransportParameters {
			initial_max_streams_uni: 2u32.into(),
			initial_max_data: 4u32.into(),
			initial_max_stream_data_uni: 42u32.into(),
			..TransportParameters::default()
		});
		let mut pending = Retransmits::default();
		let mut open = || {
			Streams {
				state: &mut server,
				pending: &mut Retransmits::default(),
				closed: false,
			}
			.open(Dir::Uni, Default::default())
			.unwrap()
		};
		let (first, second) = (open(), open());

		let mut stream = send::Stream::new(first, &mut server, &mut pending, false);
		assert_eq!(stream.write(&mut &b""[..]), Ok(0));
		assert!(!server.can_send_stream_data());
		let mut buf = Vec::new();
		assert!(written(&mut server, &mut buf, 0..100, true).is_empty());

		// Spend the connection credit, then write nothing on another stream
		let mut stream = send::Stream::new(first, &mut server, &mut pending, false);
		assert_eq!(stream.write(&mut &b"full"[..]), Ok(4));
		let mut stream = send::Stream::new(second, &mut server, &mut pending, false);
		assert_eq!(stream.write(&mut &b""[..]), Ok(0));
		assert!(!pending.data_blocked);
		assert!(server.admission.is_empty());
	}

	#[test]
	fn reset_at_after_stop_sending_drops_prefix() {
		let mut server = reset_at_server();
		let mut pending = Retransmits::default();
		let id = Streams {
			state: &mut server,
			pending: &mut Retransmits::default(),
			closed: false,
		}
		.open(Dir::Uni, Default::default())
		.unwrap();
		let mut stream = send::Stream {
			id,
			state: &mut server,
			pending: &mut pending,
			closed: false,
		};
		stream.write(&mut &b"hello world"[..]).unwrap();
		stream
			.state
			.received_stop_sending(id, 9u32.into(), &mut Retransmits::default())
			.unwrap();
		stream.reset_at(stream.offset().rewind(4), 7u32.into()).unwrap();

		let send = server.send[&id].as_ref().unwrap();
		let frame = send.reset_frame(id, true).unwrap();
		assert_eq!(frame.reliable_size, None);
		assert_eq!(frame.final_offset, VarInt(11));
		assert!(send.pending.is_fully_acked());
		assert_eq!(server.buffered_data, 0);
	}

	/// Count every raised stream limit as announced in a `MAX_STREAMS` frame
	fn announce_max_streams(state: &mut StreamsState) {
		state.sent_max_remote = state.max_remote;
	}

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

	fn reset(client: &mut StreamsState, id: StreamId, final_offset: u32) {
		let _ = client
			.received_reset(
				frame::ResetStream {
					id,
					error_code: 0u32.into(),
					final_offset: final_offset.into(),
					reliable_size: None,
				},
				&mut Retransmits::default(),
			)
			.unwrap();
	}

	fn recv<'a>(client: &'a mut StreamsState, pending: &'a mut Retransmits, id: StreamId) -> recv::Stream<'a> {
		recv::Stream {
			id,
			state: client,
			pending,
		}
	}

	/// Lease whatever has arrived on `id`, returning how many bytes are leased.
	fn lease(client: &mut StreamsState, id: StreamId) -> usize {
		let mut pending = Retransmits::default();
		assert_eq!(recv(client, &mut pending, id).peek(0).0, Poll::Ready(Ok(())));
		client.check_leases();
		client.leased(id).unwrap().len()
	}

	/// Wait on `id` for more than it has leased, as a reader decoding a message would.
	fn wait(client: &mut StreamsState, id: StreamId, want: usize) -> Poll<Result<(), recv::Error>> {
		wait_transmit(client, id, want).0
	}

	/// [`wait`], and whether it queued a frame.
	fn wait_transmit(client: &mut StreamsState, id: StreamId, want: usize) -> (Poll<Result<(), recv::Error>>, bool) {
		let mut pending = Retransmits::default();
		let result = recv(client, &mut pending, id).peek(want);
		client.check_leases();
		result
	}

	/// Set `id`'s window, zero to pause it, returning the credit it may hold.
	fn set_window(client: &mut StreamsState, id: StreamId, window: u64) -> u64 {
		let mut pending = Retransmits::default();
		let credit = recv(client, &mut pending, id).set_window(window);
		client.check_leases();
		credit
	}

	fn release(client: &mut StreamsState, id: StreamId, n: usize) {
		let mut pending = Retransmits::default();
		let mut recv = recv(client, &mut pending, id);
		recv.advance(n);
		let _ = recv.release_taken();
		client.check_leases();
	}

	fn stop(client: &mut StreamsState, id: StreamId, code: u32) -> Retransmits {
		let mut pending = Retransmits::default();
		let _ = recv(client, &mut pending, id).stop(code.into());
		client.check_leases();
		pending
	}

	/// Leased bytes keep their connection credit until released, even across a gap, and so do
	/// bytes taken or advanced past.
	#[test]
	fn lease_holds_credit_until_released() {
		let mut client = make(Side::Client);
		let initial = client.local_max_data;
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		data(&mut client, id, 0, 32, false);
		data(&mut client, id, 64, 16, false);

		assert_eq!(lease(&mut client, id), 32);
		assert_eq!(client.credit_stats().leased, 32);
		assert_eq!(client.local_max_data, initial, "leased, not returned");
		assert_eq!(lease(&mut client, id), 32, "a second lease sees the same bytes");

		let mut pending = Retransmits::default();
		let taken = recv(&mut client, &mut pending, id).take(10);
		assert_eq!(taken.len(), 10);
		assert_eq!(client.leased(id).unwrap().len(), 22);
		assert_eq!(client.local_max_data, initial, "taken, not released");

		release(&mut client, id, 2);
		assert_eq!(client.local_max_data, initial + 12);
		assert_eq!(client.credit_stats().leased, 20);
		assert_eq!(
			client.credit_stats().peak_spent,
			80,
			"the gap counts, and the peak outlives the release"
		);
	}

	/// A FIN release returns credit even if the FIN arrived after all its data.
	#[test]
	fn consumed_fin_releases_stream_and_credit() {
		for together in [true, false] {
			let mut client = make(Side::Client);
			let initial = client.local_max_data;
			let id = StreamId::new(Side::Server, Dir::Uni, 0);
			let mut pending = Retransmits::default();
			data(&mut client, id, 0, 32, together);
			let mut stream = recv(&mut client, &mut pending, id);
			let mut lease = stream.lease(1).unwrap();
			assert_eq!(lease.is_fin(), together);
			lease.advance(32);
			stream.release(lease);
			if !together {
				data(&mut client, id, 32, 0, true);
				let mut stream = recv(&mut client, &mut pending, id);
				let lease = stream.lease(1).unwrap();
				assert!(lease.is_fin() && !lease.has_remaining());
				stream.release(lease);
			}
			assert_eq!(client.local_max_data, initial + 32);
			assert_eq!(client.credit_stats().leased, 0);
			assert!(!client.recv.contains_key(&id));
			assert!(pending.stop_sending.is_empty());
		}
	}

	/// Every byte returns its credit exactly once, whether a stop or a reset ends the stream,
	/// with leased bytes outstanding and a gap the transport accounts for itself.
	#[test]
	fn lease_credit_returns_once() {
		for reset_first in [false, true] {
			let mut client = make(Side::Client);
			let initial = client.local_max_data;
			let id = StreamId::new(Side::Server, Dir::Uni, 0);
			data(&mut client, id, 0, 32, false);
			data(&mut client, id, 64, 16, false);
			assert_eq!(lease(&mut client, id), 32);

			if reset_first {
				reset(&mut client, id, 128);
				assert_eq!(
					wait(&mut client, id, 33),
					Poll::Ready(Err(recv::Error::Truncated(0u32.into())))
				);
				assert_eq!(client.local_max_data, initial + 128 - 32, "all but the lease");
			}
			let _ = stop(&mut client, id, 0);
			if !reset_first {
				// Late data below and beyond the stop is credited on arrival.
				data(&mut client, id, 32, 32, false);
				reset(&mut client, id, 128);
			}
			client.stop_sending_acked(id);
			assert!(!client.recv.contains_key(&id));
			assert!(client.leased(id).is_none());
			assert_eq!(client.local_max_data, initial + 128, "reset_first: {reset_first}");
			assert_eq!(client.credit_stats().leased, 0);
		}
	}

	#[test]
	fn lease_pays_shrink_debt() {
		let mut client = make(Side::Client);
		let initial = client.local_max_data;
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		data(&mut client, id, 0, 32, false);
		assert_eq!(lease(&mut client, id), 32);
		client.set_receive_window((client.receive_window - 16).try_into().unwrap());
		release(&mut client, id, 32);
		assert_eq!(client.local_max_data, initial + 16);
	}

	/// A want the connection window can never hold fails rather than waits forever.
	#[test]
	fn want_beyond_the_window_is_too_large() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		data(&mut client, id, 0, 32, false);
		let window = client.receive_window as usize;
		assert!(matches!(wait(&mut client, id, window), Poll::Pending));
		assert_eq!(
			wait(&mut client, id, window + 1),
			Poll::Ready(Err(recv::Error::TooLarge))
		);

		// Taken bytes do not: a frame past the window waits, and gives way to eviction.
		let mut pending = Retransmits::default();
		let _ = recv(&mut client, &mut pending, id).take(10);
		assert!(matches!(wait(&mut client, id, window - 9), Poll::Pending));
	}

	/// A connection with a 2 * `window` receive window, and its streams 0 and 1.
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

	/// A reader parked on each of a set of streams, to tell which of them a change woke
	struct Readers(Vec<(StreamId, Counter, usize)>);

	impl Readers {
		/// Park a reader on each of `ids`
		fn park(client: &mut StreamsState, ids: &[StreamId]) -> Self {
			let readers = Self(ids.iter().map(|&id| (id, Counter::new(), 0)).collect());
			readers.register(client);
			readers
		}

		fn register(&self, client: &mut StreamsState) {
			for (id, waiter, _) in &self.0 {
				client.waits.register(*id, Wait::Read, waiter);
			}
		}

		/// Drop the reader of `id`, as a reader that stops its stream goes away rather than wake to
		/// its own stop
		fn unpark(&mut self, id: StreamId) {
			self.0.retain(|(parked, ..)| *parked != id);
		}

		/// The streams whose reader woke since the last call, in the order they were parked, each
		/// parked again
		///
		/// Wakes count rather than order, so this cannot tell which of two woke first.
		fn woken(&mut self, client: &mut StreamsState) -> Vec<StreamId> {
			let woken = self
				.0
				.iter_mut()
				.filter_map(|(id, waiter, seen)| {
					let wakes = waiter.wakes();
					(mem::replace(seen, wakes) != wakes).then_some(*id)
				})
				.collect();
			self.register(client);
			woken
		}
	}

	/// Credit an eviction frees pays a shrunk window's debt first, so eviction goes on until the
	/// peer has credit again; stopping at one victim would leave the other readers and the peer
	/// waiting on each other.
	#[test]
	fn stuck_window_evicts_past_shrink_debt() {
		const WINDOW: u64 = 1000;
		let mut client = StreamsState::new(
			Side::Client,
			128u32.into(),
			128u32.into(),
			1024 * 1024,
			VarInt::from_u64(3 * WINDOW).unwrap(),
			VarInt::from_u64(3 * WINDOW).unwrap(),
		);
		let ids = [0, 1, 2].map(|index| StreamId::new(Side::Server, Dir::Uni, index));
		let mut readers = Readers::park(&mut client, &ids);
		for id in ids {
			data(&mut client, id, 0, WINDOW as usize, false);
			assert_eq!(lease(&mut client, id), WINDOW as usize);
		}
		assert_eq!(readers.woken(&mut client), ids);
		for id in &ids[1..] {
			set_window(&mut client, *id, 0);
		}
		let max_data = client.local_max_data;
		client.set_receive_window(VarInt::from_u64(3 * WINDOW / 2).unwrap());

		let want = WINDOW as usize + 1;
		assert!(matches!(wait(&mut client, ids[0], want), Poll::Pending));
		assert_eq!(client.credit_stats().evicted, 2);
		assert_eq!(readers.woken(&mut client), [ids[1], ids[2]]);
		assert_eq!(client.local_max_data, max_data + WINDOW / 2);
		assert!(client.leased(ids[0]).is_some() && !client.is_evicted(ids[0]));
	}

	/// However its reader consumes tiny frames, and however many arrive, the lease holds copies
	/// of their bytes, not the receive buffers they arrived in, so a byte of credit cannot pin a
	/// whole batch of datagrams, and the copies stay few chunks.
	#[test]
	fn lease_releases_datagram_buffers() {
		#[derive(Debug, Clone, Copy)]
		enum Reader {
			/// Waits for more than has arrived, as a reader decoding a message does.
			Wait,
			/// Leases what arrived and parks without consuming it.
			Park,
			/// Takes each byte as it arrives and keeps it, as a reader handing payload on does.
			Take,
		}
		for (reader, frames) in [Reader::Wait, Reader::Park, Reader::Take]
			.into_iter()
			.flat_map(|reader| [(reader, 8), (reader, 1024)])
		{
			let mut client = make(Side::Client);
			let id = StreamId::new(Side::Server, Dir::Uni, 0);
			let buffers: Vec<Bytes> = (0..frames).map(|_| Bytes::from(vec![0u8; 4096])).collect();
			let mut taken = Vec::new();
			for (offset, buffer) in buffers.iter().enumerate() {
				let _ = client
					.received(
						frame::Stream {
							id,
							offset: offset as u64,
							fin: false,
							data: buffer.slice(..1),
						},
						&mut Retransmits::default(),
					)
					.unwrap();
				let mut pending = Retransmits::default();
				let mut recv = recv(&mut client, &mut pending, id);
				match reader {
					Reader::Wait => assert!(matches!(recv.peek(buffers.len() + 1).0, Poll::Pending)),
					Reader::Park => assert_eq!(recv.peek(1).0, Poll::Ready(Ok(()))),
					Reader::Take => {
						assert_eq!(recv.peek(1).0, Poll::Ready(Ok(())));
						taken.push(recv.take(usize::MAX));
					}
				}
			}
			assert!(
				buffers.into_iter().all(|buffer| buffer.is_unique()),
				"{reader:?} pins a receive buffer of {frames}"
			);
			let leased = client.leased(id).unwrap();
			assert_eq!(leased.len() + taken.len(), frames);
			assert!(
				leased.chunks().count() <= frames.ilog2() as usize + 1,
				"{reader:?} keeps {} chunks of {frames}",
				leased.chunks().count()
			);
		}
	}

	/// A peer can spend the window across many streams before any reader looks, so every reader
	/// then waits on a stuck window. Each wait checks it in amortized constant time, so a hostile
	/// peer cannot make the stuck check quadratic.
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

	/// A consume whose credit only pays a shrunk window's debt reruns the stuck pass: the
	/// readers that would have rerun it are already waiting, and the peer is still blocked.
	#[test]
	fn consume_into_shrink_debt_evicts() {
		const WINDOW: u64 = 1000;
		let mut client = StreamsState::new(
			Side::Client,
			128u32.into(),
			128u32.into(),
			1024 * 1024,
			VarInt::from_u64(3 * WINDOW).unwrap(),
			VarInt::from_u64(3 * WINDOW).unwrap(),
		);
		let ids = [0, 1, 2].map(|index| StreamId::new(Side::Server, Dir::Uni, index));
		let mut readers = Readers::park(&mut client, &ids);
		for id in ids {
			data(&mut client, id, 0, WINDOW as usize, false);
		}
		assert_eq!(lease(&mut client, ids[1]), WINDOW as usize);
		assert_eq!(lease(&mut client, ids[2]), WINDOW as usize);
		let max_data = client.local_max_data;
		client.set_receive_window(VarInt::from_u64(2 * WINDOW).unwrap());

		// The first stream has data its reader has not looked at, so nothing is evicted yet.
		for id in [ids[1], ids[2]] {
			assert!(matches!(wait(&mut client, id, WINDOW as usize + 1), Poll::Pending));
		}
		assert_eq!(client.credit_stats().evicted, 0);
		readers.woken(&mut client);

		// Its reader finishes a unit and parks; the credit only pays the debt.
		assert_eq!(lease(&mut client, ids[0]), WINDOW as usize);
		release(&mut client, ids[0], WINDOW as usize);
		assert_eq!(client.credit_stats().evicted, 1);
		assert_eq!(readers.woken(&mut client), [ids[2]]);
		assert_eq!(client.local_max_data, max_data + WINDOW);
	}

	/// Restoring a lease after peeking data (as `moq-net` does between `poll_has_more` and decoding)
	/// must not evict an active reader just because another stream waits on a full window.
	#[test]
	fn restore_mid_decode_does_not_evict_active_reader() {
		const WINDOW: u64 = 1000;
		let (mut client, [waiting, ready]) = stuck(WINDOW);
		data(&mut client, waiting, 0, WINDOW as usize, false);
		assert_eq!(lease(&mut client, waiting), WINDOW as usize);
		assert!(matches!(wait(&mut client, waiting, 2000), Poll::Pending));

		// The last of the window arrives for a newer (lower-ranked) stream, holding eviction off.
		data(&mut client, ready, 0, WINDOW as usize, false);
		assert_eq!(client.credit_stats().evicted, 0);

		// Its reader peeks and restores the lease before decoding and releasing it.
		let mut pending = Retransmits::default();
		let mut stream = recv(&mut client, &mut pending, ready);
		let held = stream.lease(1).unwrap();
		assert_eq!(held.remaining(), WINDOW as usize);
		stream.restore(held);
		client.check_leases();
		assert_eq!(client.credit_stats().evicted, 0);

		// The immediate decode still finds its bytes and frees the window without evicting either.
		let mut stream = recv(&mut client, &mut pending, ready);
		let mut held = stream.lease(1).unwrap();
		assert_eq!(held.remaining(), WINDOW as usize);
		held.advance(WINDOW as usize);
		stream.release(held);
		client.check_leases();
		assert_eq!(client.credit_stats().evicted, 0);
	}

	/// A plain read whose credit only pays a shrunk window's debt reruns the stuck pass, which
	/// its unread data held off: the leasing readers are already waiting, and the peer is still
	/// blocked.
	#[test]
	fn read_into_shrink_debt_evicts() {
		const WINDOW: u64 = 1000;
		let mut client = StreamsState::new(
			Side::Client,
			128u32.into(),
			128u32.into(),
			1024 * 1024,
			VarInt::from_u64(3 * WINDOW).unwrap(),
			VarInt::from_u64(3 * WINDOW).unwrap(),
		);
		let [plain, old, new] = [0, 1, 2].map(|index| StreamId::new(Side::Server, Dir::Uni, index));
		let mut readers = Readers::park(&mut client, &[old, new]);
		for id in [plain, old, new] {
			data(&mut client, id, 0, WINDOW as usize, false);
		}
		for id in [old, new] {
			assert_eq!(lease(&mut client, id), WINDOW as usize);
			assert!(matches!(wait(&mut client, id, WINDOW as usize + 1), Poll::Pending));
		}
		assert_eq!(client.credit_stats().evicted, 0);
		readers.woken(&mut client);
		let max_data = client.local_max_data;
		client.set_receive_window(VarInt::from_u64(2 * WINDOW).unwrap());

		let mut pending = Retransmits::default();
		let mut stream = recv(&mut client, &mut pending, plain);
		let mut chunks = stream.test_reader();
		assert_eq!(chunks.next(usize::MAX).unwrap().unwrap().len(), WINDOW as usize);

		assert!(pending.max_data);
		assert_eq!(client.credit_stats().evicted, 1);
		assert_eq!(readers.woken(&mut client), [new]);
		assert_eq!(client.local_max_data, max_data + WINDOW);
	}

	/// Shrinking the window under a reader waiting for more than it can now hold wakes it to
	/// fail, rather than leave it parked for bytes the peer can never send.
	#[test]
	fn shrink_below_a_want_wakes_it() {
		const WINDOW: u64 = 1000;
		let (mut client, [id, _]) = stuck(WINDOW);
		let mut readers = Readers::park(&mut client, &[id]);
		data(&mut client, id, 0, 10, false);
		readers.woken(&mut client);
		assert!(matches!(wait(&mut client, id, 1500), Poll::Pending));
		assert_eq!(readers.woken(&mut client), []);

		client.set_receive_window(VarInt::from_u64(WINDOW).unwrap());
		assert_eq!(readers.woken(&mut client), [id]);
		assert_eq!(wait(&mut client, id, 1500), Poll::Ready(Err(recv::Error::TooLarge)));
	}

	/// Shrinking the window lowers the batch a `MAX_DATA` waits for, so credit the old window
	/// batched may be due at once.
	#[test]
	fn shrink_sends_batched_credit() {
		const WINDOW: u64 = 8000;
		let (mut client, [id, _]) = stuck(WINDOW / 2);
		data(&mut client, id, 0, 500, false);
		let mut pending = Retransmits::default();
		let mut stream = recv(&mut client, &mut pending, id);
		let mut chunks = stream.test_reader();
		let _ = chunks.next(usize::MAX).unwrap();

		assert!(!pending.max_data, "under an eighth of the window");
		assert!(client.set_receive_window(VarInt::from_u64(WINDOW / 2).unwrap()));
	}

	/// A reader waiting behind a gap is not stuck: retransmitting the missing bytes spends no
	/// connection credit, so ordinary loss on a full window evicts nothing.
	#[test]
	fn gap_is_not_a_stuck_window() {
		const WINDOW: u64 = 1000;
		let (mut client, ids) = stuck(WINDOW);
		// A packet of the first stream is lost; the bytes after it spend the rest of its share.
		data(&mut client, ids[0], 0, 100, false);
		data(&mut client, ids[0], 200, (WINDOW - 200) as usize, false);
		assert_eq!(lease(&mut client, ids[0]), 100);
		assert!(matches!(wait(&mut client, ids[0], WINDOW as usize), Poll::Pending));
		data(&mut client, ids[1], 0, WINDOW as usize, false);
		assert_eq!(lease(&mut client, ids[1]), WINDOW as usize);
		assert!(matches!(wait(&mut client, ids[1], WINDOW as usize + 1), Poll::Pending));
		assert_eq!(client.credit_stats().evicted, 0);
		assert_eq!(client.local_max_data, client.data_recvd, "the peer is blocked");

		// The retransmission completes the first stream's unit, whose release frees its credit.
		data(&mut client, ids[0], 100, 100, false);
		assert_eq!(lease(&mut client, ids[0]), WINDOW as usize);
		release(&mut client, ids[0], WINDOW as usize);
		assert_eq!(client.credit_stats().evicted, 0);
		assert!(client.local_max_data > client.data_recvd, "the peer has credit");
	}

	/// Stopping a finished stream's lease returns credit that may only pay a shrunk window's debt,
	/// so the stop reruns the stuck pass as a release does.
	#[test]
	fn stop_finished_lease_into_shrink_debt_evicts() {
		const WINDOW: u64 = 1000;
		let mut client = StreamsState::new(
			Side::Client,
			128u32.into(),
			128u32.into(),
			1024 * 1024,
			VarInt::from_u64(3 * WINDOW).unwrap(),
			VarInt::from_u64(3 * WINDOW).unwrap(),
		);
		let ids = [0, 1, 2].map(|index| StreamId::new(Side::Server, Dir::Uni, index));
		let mut readers = Readers::park(&mut client, &ids);
		data(&mut client, ids[0], 0, WINDOW as usize, true);
		for id in [ids[1], ids[2]] {
			data(&mut client, id, 0, WINDOW as usize, false);
			assert_eq!(lease(&mut client, id), WINDOW as usize);
		}
		let max_data = client.local_max_data;
		client.set_receive_window(VarInt::from_u64(2 * WINDOW).unwrap());
		for id in [ids[1], ids[2]] {
			assert!(matches!(wait(&mut client, id, WINDOW as usize + 1), Poll::Pending));
		}
		readers.woken(&mut client);

		// The first reader leases the whole finished stream, then stops it; the credit only pays
		// the debt.
		assert_eq!(lease(&mut client, ids[0]), WINDOW as usize);
		assert!(client.leased(ids[0]).unwrap().is_fin());
		assert_eq!(client.credit_stats().evicted, 0);
		let mut pending = Retransmits::default();
		readers.unpark(ids[0]);
		assert!(recv(&mut client, &mut pending, ids[0]).stop(0u32.into()).is_ok());
		assert_eq!(client.credit_stats().evicted, 1);
		assert_eq!(readers.woken(&mut client), [ids[2]]);
		assert_eq!(client.local_max_data, max_data + WINDOW);
	}

	/// Credit a stopped stream's arrival returns may only pay a shrunk window's debt, leaving the
	/// peer blocked behind readers that are already waiting, so the arrival reruns the stuck pass.
	#[test]
	fn stopped_arrival_into_shrink_debt_evicts() {
		const WINDOW: u64 = 1000;
		let mut client = StreamsState::new(
			Side::Client,
			128u32.into(),
			128u32.into(),
			1024 * 1024,
			VarInt::from_u64(3 * WINDOW).unwrap(),
			VarInt::from_u64(3 * WINDOW).unwrap(),
		);
		let ids = [0, 1, 2].map(|index| StreamId::new(Side::Server, Dir::Uni, index));
		let mut readers = Readers::park(&mut client, &ids);
		data(&mut client, ids[0], 0, 1, false);
		let _ = stop(&mut client, ids[0], 0);
		for id in [ids[1], ids[2]] {
			data(&mut client, id, 0, WINDOW as usize, false);
			assert_eq!(lease(&mut client, id), WINDOW as usize);
			assert!(matches!(wait(&mut client, id, WINDOW as usize + 1), Poll::Pending));
		}
		client.set_receive_window(VarInt::from_u64(2 * WINDOW).unwrap());
		readers.woken(&mut client);

		// The peer spends the rest of its credit on the stopped stream; the debt absorbs it.
		data(&mut client, ids[0], 1, WINDOW as usize, false);
		assert_eq!(client.credit_stats().evicted, 1);
		assert_eq!(readers.woken(&mut client), [ids[2]], "newest first");
		assert!(client.local_max_data > client.data_recvd, "the peer has credit");
	}

	/// Repeated frames at the peer's limit spend and return no credit, so they skip the stuck
	/// check rather than each paying for it.
	#[test]
	fn creditless_arrivals_skip_the_stuck_check() {
		const WINDOW: u64 = 1000;
		let (mut client, ids) = stuck(WINDOW);
		data(&mut client, ids[1], 0, 10, false);
		let _ = stop(&mut client, ids[1], 0);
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

	/// A reset that wakes a waiting reader leaves it ready to observe the reset and release its
	/// credit, so another reader's stuck check must not evict anyone in the meantime.
	#[test]
	fn reset_wake_is_not_stuck() {
		const WINDOW: u64 = 1000;
		let (mut client, ids) = stuck(WINDOW);
		data(&mut client, ids[0], 0, WINDOW as usize, false);
		assert_eq!(lease(&mut client, ids[0]), WINDOW as usize);
		assert!(matches!(wait(&mut client, ids[0], WINDOW as usize + 1), Poll::Pending));
		data(&mut client, ids[1], 0, WINDOW as usize, false);
		assert_eq!(lease(&mut client, ids[1]), WINDOW as usize);

		reset(&mut client, ids[0], WINDOW as u32);
		assert!(matches!(wait(&mut client, ids[1], WINDOW as usize + 1), Poll::Pending));
		assert_eq!(client.credit_stats().evicted, 0);
		assert_eq!(
			wait(&mut client, ids[0], WINDOW as usize + 1),
			Poll::Ready(Err(recv::Error::Truncated(0u32.into())))
		);
	}

	/// A reset's final size spends credit like data does, so it counts toward the peak.
	#[test]
	fn reset_counts_toward_peak() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		data(&mut client, id, 0, 10, false);
		reset(&mut client, id, 100);
		assert_eq!(client.credit_stats().peak_spent, 100);
	}

	/// Shrinking the window keeps the limit already advertised, so the peer's credit spent past
	/// the new window still counts toward the peak.
	#[test]
	fn shrink_debt_counts_toward_peak() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		data(&mut client, id, 0, 500, false);
		client.set_receive_window(100u32.into());
		data(&mut client, id, 500, 500, false);
		assert_eq!(client.credit_stats().peak_spent, 1000);
	}

	/// Bytes a reader took outlive an eviction until it stops the stream, so their credit
	/// returns only then, and nothing else is evicted meanwhile: the window is held by the
	/// evicted reader until it stops.
	#[test]
	fn evicted_taken_bytes_keep_credit_until_stop() {
		const WINDOW: u64 = 1000;
		let at = |secs| Instant::ZERO.saturating_add(Duration::from_secs(secs));
		let held = |client: &StreamsState| {
			let held = client.credit_stats().held;
			(held.readers, held.evicted)
		};
		let (mut client, ids) = stuck(WINDOW);
		let mut readers = Readers::park(&mut client, &ids);
		let mut pending = Retransmits::default();
		for id in ids {
			data(&mut client, id, 0, WINDOW as usize, false);
			assert_eq!(lease(&mut client, id), WINDOW as usize);
			let _ = recv(&mut client, &mut pending, id).take(WINDOW as usize);
		}
		assert_eq!(readers.woken(&mut client), ids);
		let max_data = client.local_max_data;
		// Debt as large as one stream's bytes, so the first stop only pays it.
		client.set_receive_window(VarInt::from_u64(WINDOW).unwrap());

		assert!(matches!(wait(&mut client, ids[0], 1), Poll::Pending));
		assert_eq!(readers.woken(&mut client), [ids[1]]);
		assert_eq!(client.credit_stats().evicted, 1);
		assert_eq!(client.credit_stats().leased, 2 * WINDOW, "taken credit stays held");
		assert!(matches!(wait(&mut client, ids[0], 1), Poll::Pending));
		assert_eq!(client.credit_stats().evicted, 1, "waits for the stop");
		client.observe_credit(at(1), false);
		client.observe_credit(at(3), false);
		assert_eq!(held(&client), (Duration::ZERO, Duration::from_secs(2)));
		// A reader watching for a reset instead of reading learns of it too.
		assert_eq!(
			recv(&mut client, &mut pending, ids[1]).received_reset(),
			Err(recv::Error::Evicted)
		);
		assert_eq!(wait(&mut client, ids[1], 1), Poll::Ready(Err(recv::Error::Evicted)));

		// The stop pays the debt alone, so eviction resumes with the other stream.
		readers.unpark(ids[1]);
		let _ = stop(&mut client, ids[1], 0);
		assert_eq!(
			recv(&mut client, &mut pending, ids[1]).received_reset(),
			Err(recv::Error::Closed)
		);
		assert_eq!(client.local_max_data, max_data);
		assert_eq!(client.credit_stats().evicted, 2);
		assert_eq!(readers.woken(&mut client), [ids[0]]);
		let _ = stop(&mut client, ids[0], 0);
		assert_eq!(client.credit_stats().leased, 0);
		assert_eq!(client.local_max_data, max_data + WINDOW);
		// The first look after the last stop ends the hold, up to which it counts.
		client.observe_credit(at(4), false);
		client.observe_credit(at(8), false);
		assert_eq!(held(&client), (Duration::ZERO, Duration::from_secs(3)));
	}

	/// Once the peer has spent the window and every reader waits for more than it has, the
	/// lowest-priority stream is evicted: its credit returns, its reader wakes to an error, and
	/// the peer hears only when the application stops it.
	#[test]
	fn stuck_window_evicts_the_lowest_priority() {
		const WINDOW: u64 = 1000;
		let (mut client, [low, high]) = stuck(WINDOW);
		let mut readers = Readers::park(&mut client, &[low, high]);
		data(&mut client, high, 0, WINDOW as usize, false);
		data(&mut client, low, 0, WINDOW as usize - 1, false);
		let mut pending = Retransmits::default();
		recv(&mut client, &mut pending, low).set_priority(-1);
		recv(&mut client, &mut pending, high).set_priority(1);
		assert_eq!(readers.woken(&mut client), [low, high]);
		assert_eq!(lease(&mut client, high), WINDOW as usize);
		assert_eq!(lease(&mut client, low), WINDOW as usize - 1);
		assert!(matches!(wait(&mut client, high, 2000), Poll::Pending));
		assert!(matches!(wait(&mut client, low, 2000), Poll::Pending));
		assert!(
			client.leased(low).is_some() && !client.is_evicted(low),
			"a byte of credit left"
		);
		assert_eq!(client.credit_stats().evicted, 0);

		data(&mut client, low, WINDOW - 1, 1, false);
		// The arrival woke the reader of `low`, which may yet consume.
		assert_eq!(readers.woken(&mut client), [low]);
		assert!(client.leased(low).is_some() && !client.is_evicted(low));
		let blocked = wait_transmit(&mut client, low, 2000);
		assert_eq!(blocked, (Poll::Pending, true));
		assert_eq!(readers.woken(&mut client), [low], "the evicted reader wakes");
		assert_eq!(wait(&mut client, low, 1), Poll::Ready(Err(recv::Error::Evicted)));
		assert_eq!(client.credit_stats().leased, WINDOW);
		assert_eq!(client.credit_stats().evicted, 1);
		assert_eq!(client.local_max_data, 3 * WINDOW, "the evicted credit returns");
		assert_eq!(lease(&mut client, high), WINDOW as usize, "the other keeps its bytes");

		let stopped = stop(&mut client, low, 7);
		assert_eq!(stopped.stop_sending.len(), 1, "the application's code tells the peer");
		assert_eq!(stopped.stop_sending[0].error_code, 7u32.into());
		// Late data on the evicted stream is credited on arrival.
		data(&mut client, low, WINDOW, 10, true);
		assert_eq!(client.local_max_data, 3 * WINDOW + 10);
	}

	/// A reader whose own wait evicts its stream hears of it at once, rather than parking after
	/// the eviction's wake went by.
	#[test]
	fn self_eviction_does_not_park() {
		use std::task::Poll;

		use crate::connection::waits::Counter;

		const WINDOW: u64 = 1000;
		let (mut client, [low, high]) = stuck(WINDOW);
		data(&mut client, high, 0, WINDOW as usize, false);
		data(&mut client, low, 0, WINDOW as usize - 1, false);
		let mut pending = Retransmits::default();
		recv(&mut client, &mut pending, low).set_priority(-1);
		recv(&mut client, &mut pending, high).set_priority(1);
		assert_eq!(lease(&mut client, high), WINDOW as usize);
		assert_eq!(lease(&mut client, low), WINDOW as usize - 1);
		assert!(matches!(wait(&mut client, high, 2000), Poll::Pending));
		assert!(matches!(wait(&mut client, low, 2000), Poll::Pending));
		data(&mut client, low, WINDOW - 1, 1, false);
		assert!(client.leased(low).is_some() && !client.is_evicted(low));

		// This wait spends the last byte of credit and evicts its own stream.
		let waiter = Counter::new();
		let poll = recv(&mut client, &mut pending, low).poll_lease(&waiter, 2000);
		assert!(matches!(poll, Poll::Ready(Err(recv::Error::Evicted))));
		assert!(pending.max_data);
		assert_eq!(client.credit_stats().evicted, 1);
	}

	/// A frame past the window: once its taken bytes fill the window, waiting for one more
	/// evicts it like any stuck holder, so its group reads as evicted rather than broken. The
	/// credit returns when the reader stops the stream and lets go of what it took.
	#[test]
	fn a_frame_past_the_window_is_evicted() {
		const WINDOW: u64 = 1000;
		let (mut client, [frame, _]) = stuck(WINDOW / 2);
		data(&mut client, frame, 0, WINDOW as usize, false);
		assert_eq!(lease(&mut client, frame), WINDOW as usize);
		let mut pending = Retransmits::default();
		let taken = recv(&mut client, &mut pending, frame).take(usize::MAX);
		assert_eq!(taken.len(), WINDOW as usize);

		assert_eq!(wait_transmit(&mut client, frame, 1), (Poll::Pending, true));
		assert_eq!(wait(&mut client, frame, 1), Poll::Ready(Err(recv::Error::Evicted)));
		assert_eq!(client.local_max_data, WINDOW, "the taken bytes are still held");
		drop(taken);
		let _ = stop(&mut client, frame, 0);
		assert_eq!(client.local_max_data, 2 * WINDOW, "the evicted credit returns");
	}

	/// Ties go to the newest stream; a paused holder that never waits is a candidate too.
	#[test]
	fn stuck_window_evicts_the_newest_tie() {
		const WINDOW: u64 = 1000;
		let (mut client, [old, new]) = stuck(WINDOW);
		data(&mut client, old, 0, WINDOW as usize, false);
		// Never leased again after this: its owner parked.
		assert_eq!(lease(&mut client, old), WINDOW as usize);
		set_window(&mut client, old, 0);
		data(&mut client, new, 0, WINDOW as usize, false);
		assert!(matches!(wait(&mut client, new, 2000), Poll::Pending));
		assert_eq!(wait(&mut client, new, 1), Poll::Ready(Err(recv::Error::Evicted)));
		assert_eq!(lease(&mut client, old), WINDOW as usize);
	}

	/// A lease moves its bytes out; restoring it keeps their credit, and releasing it after a
	/// partial read returns only the read bytes' credit.
	#[test]
	fn lease_moves_out_and_back() {
		const WINDOW: u64 = 1000;
		let (mut client, [id, _]) = stuck(WINDOW);
		data(&mut client, id, 0, 600, false);
		let mut pending = Retransmits::default();
		let mut stream = recv(&mut client, &mut pending, id);

		let lease = stream.lease(0).unwrap();
		assert_eq!(lease.remaining(), 600);
		assert!(!lease.is_fin());
		assert_eq!(stream.state.leased(id).unwrap().len(), 0, "moved out, not copied");
		stream.restore(lease);
		assert_eq!(stream.state.credit_stats().leased, 600);

		let mut lease = stream.lease(0).unwrap();
		assert_eq!(lease.remaining(), 600, "restored bytes are leased again");
		lease.advance(250);
		stream.release(lease);
		assert_eq!(stream.state.credit_stats().leased, 350);
		assert_eq!(stream.lease(0).unwrap().remaining(), 350);
	}

	/// Restoring a FIN lease preserves its unread bytes and stream slot.
	#[test]
	fn unread_lease_holds_the_end_off() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		data(&mut client, id, 0, 32, true);
		let mut pending = Retransmits::default();
		let mut stream = recv(&mut client, &mut pending, id);

		let lease = stream.lease(0).unwrap();
		assert!(lease.is_fin());
		stream.restore(lease);

		let mut lease = stream.lease(0).unwrap();
		assert_eq!(lease.remaining(), 32, "the bytes survive");
		lease.advance(32);
		stream.release(lease);
		assert!(matches!(
			stream.try_lease(1),
			Poll::Ready(Err(crate::recv::Error::Closed))
		));
		assert!(!client.recv.contains_key(&id), "freed once read");
	}

	/// Leasing again before handing the last lease back would lose its bytes.
	#[test]
	#[should_panic(expected = "leased again before the last lease was handed back")]
	fn lease_twice_panics() {
		let (mut client, [id, _]) = stuck(1000);
		data(&mut client, id, 0, 100, false);
		let mut pending = Retransmits::default();
		let mut stream = recv(&mut client, &mut pending, id);
		let _lease = stream.lease(0).unwrap();
		let _ = stream.lease(0);
	}

	/// A lease out with its reader may be about to free the window, so nothing is evicted until
	/// it comes back.
	#[test]
	fn lease_out_holds_eviction_off() {
		const WINDOW: u64 = 1000;
		let (mut client, [old, new]) = stuck(WINDOW);
		data(&mut client, old, 0, WINDOW as usize, false);
		let mut pending = Retransmits::default();
		let mut held = recv(&mut client, &mut pending, old).lease(0).unwrap();
		data(&mut client, new, 0, WINDOW as usize, false);
		assert!(matches!(wait(&mut client, new, 2000), Poll::Pending));
		assert_eq!(client.credit_stats().evicted, 0);

		held.set_window(0);
		recv(&mut client, &mut pending, old).restore(held);
		assert_eq!(wait(&mut client, new, 1), Poll::Ready(Err(recv::Error::Evicted)));
	}

	/// A dropped lease holds eviction off like one still out, and stopping its stream returns
	/// the credit it held, so the window recovers without evicting anything else.
	#[test]
	fn stop_recovers_a_dropped_lease() {
		const WINDOW: u64 = 1000;
		let (mut client, [old, new]) = stuck(WINDOW);
		data(&mut client, old, 0, WINDOW as usize, false);
		let mut pending = Retransmits::default();
		let _ = recv(&mut client, &mut pending, old).lease(0).unwrap();
		data(&mut client, new, 0, WINDOW as usize, false);
		assert!(matches!(wait(&mut client, new, 2000), Poll::Pending));
		assert_eq!(client.credit_stats().leased, 2 * WINDOW);

		let max_data = client.local_max_data;
		let pending = stop(&mut client, old, 0);
		assert_eq!(
			client.credit_stats().leased,
			WINDOW,
			"the dropped lease's credit returned"
		);
		assert_eq!(client.local_max_data, max_data + WINDOW, "and granted to the peer");
		assert!(pending.max_data, "in a MAX_DATA frame");
		assert!(matches!(wait(&mut client, new, 2000), Poll::Pending));
		assert_eq!(client.credit_stats().evicted, 0);
	}

	/// A lease handed to another stream would land its bytes there and underflow its counts.
	#[test]
	#[should_panic(expected = "lease handed back to another stream")]
	fn lease_on_another_stream_panics() {
		let (mut client, [a, b]) = stuck(1000);
		data(&mut client, a, 0, 100, false);
		let mut pending = Retransmits::default();
		let lease = recv(&mut client, &mut pending, a).lease(0).unwrap();
		recv(&mut client, &mut pending, b).release(lease);
	}

	/// The same stream ID on another connection is another stream.
	#[test]
	#[should_panic(expected = "lease handed back to another stream")]
	fn lease_on_another_connection_panics() {
		let (mut client, [id, _]) = stuck(1000);
		let (mut other, _) = stuck(1000);
		data(&mut client, id, 0, 100, false);
		data(&mut other, id, 0, 100, false);
		let mut pending = Retransmits::default();
		let lease = recv(&mut client, &mut pending, id).lease(0).unwrap();
		let _ = recv(&mut other, &mut pending, id).lease(0).unwrap();
		recv(&mut other, &mut pending, id).restore(lease);
	}

	/// A stream nobody has leased yet may have a reader about to run, so it holds eviction off
	/// until its reader looks, and the window counts as held by readers meanwhile.
	#[test]
	fn unleased_stream_holds_eviction_off() {
		const WINDOW: u64 = 1000;
		let at = |secs| Instant::ZERO.saturating_add(Duration::from_secs(secs));
		let held = |client: &StreamsState| {
			let held = client.credit_stats().held;
			(held.readers, held.evicted)
		};
		let (mut client, [waiting, fresh]) = stuck(WINDOW);
		data(&mut client, waiting, 0, WINDOW as usize, false);
		assert_eq!(lease(&mut client, waiting), WINDOW as usize);
		// Half the window spent holds nothing.
		client.observe_credit(at(1), false);
		data(&mut client, fresh, 0, WINDOW as usize, false);
		let mut pending = Retransmits::default();
		recv(&mut client, &mut pending, fresh).set_priority(-1);
		assert!(matches!(wait(&mut client, waiting, 2000), Poll::Pending));
		assert_eq!(client.credit_stats().evicted, 0);
		assert_eq!(held(&client), (Duration::ZERO, Duration::ZERO));
		client.observe_credit(at(2), false);
		client.observe_credit(at(5), false);
		assert_eq!(held(&client), (Duration::from_secs(3), Duration::ZERO));

		assert_eq!(lease(&mut client, fresh), WINDOW as usize);
		let (blocked, transmit) = wait_transmit(&mut client, fresh, 2000);
		assert_eq!(blocked, Poll::Pending);
		assert!(transmit);
		assert_eq!(wait(&mut client, fresh, 1), Poll::Ready(Err(recv::Error::Evicted)));
		assert_eq!(lease(&mut client, waiting), WINDOW as usize);
		// The eviction freed the window; it took nothing, so nothing holds the window after.
		client.observe_credit(at(6), false);
		client.observe_credit(at(9), false);
		assert_eq!(held(&client), (Duration::from_secs(4), Duration::ZERO));
	}

	/// A reader that took part of what it leased comes back for the rest, so its stream holds
	/// eviction off between polls like one with bytes it never leased.
	#[test]
	fn untaken_bytes_hold_eviction_off() {
		const WINDOW: u64 = 1000;
		let (mut client, [reading, waiting]) = stuck(WINDOW);
		data(&mut client, reading, 0, WINDOW as usize, false);
		assert_eq!(lease(&mut client, reading), WINDOW as usize);
		release(&mut client, reading, 400);

		let room = (client.local_max_data - client.data_recvd) as usize;
		data(&mut client, waiting, 0, room, false);
		let want = 2 * WINDOW as usize;
		assert!(matches!(wait(&mut client, waiting, want), Poll::Pending));
		assert_eq!(client.credit_stats().evicted, 0);
		assert_eq!(lease(&mut client, reading), 600);
	}

	/// A zero window gives up the bytes its reader has yet to take, whether it ever leased them,
	/// whether they arrived before the pause or after, and whether the window was spent already.
	/// Any other window protects them again.
	#[test]
	fn a_paused_stream_gives_way() {
		const WINDOW: u64 = 1000;
		#[derive(Debug, Clone, Copy, PartialEq)]
		enum Pause {
			/// Before anything arrived
			First,
			/// While the peer still has credit
			Early,
			/// Once the window is spent
			Spent,
		}
		let pauses = [Pause::First, Pause::Early, Pause::Spent];
		for (pause, leased, resume) in pauses
			.into_iter()
			.flat_map(|pause| [false, true].map(|leased| (pause, leased)))
			.flat_map(|(pause, leased)| [false, true].map(|resume| (pause, leased, resume)))
		{
			let case = format!("pause: {pause:?}, leased: {leased}, resume: {resume}");
			let (mut client, [paused, waiting]) = stuck(WINDOW);
			data(&mut client, paused, 0, 0, false);
			// First in the eviction order, so a pass takes it unless it is no candidate.
			let mut pending = Retransmits::default();
			recv(&mut client, &mut pending, paused).set_priority(-1);
			if pause == Pause::First {
				set_window(&mut client, paused, 0);
			}
			data(&mut client, paused, 0, WINDOW as usize, false);
			if leased {
				assert_eq!(lease(&mut client, paused), WINDOW as usize);
			}
			if pause == Pause::Early {
				assert_eq!(set_window(&mut client, paused, 0), 2 * WINDOW, "{case}");
			}
			if resume {
				set_window(&mut client, paused, 1);
			}

			data(&mut client, waiting, 0, WINDOW as usize, false);
			let want = WINDOW as usize + 1;
			assert!(matches!(wait(&mut client, waiting, want), Poll::Pending));
			if pause == Pause::Spent && !resume {
				assert!(!client.is_evicted(paused), "{case}");
				assert_eq!(set_window(&mut client, paused, 0), 0, "{case}: nothing left to hold");
			}
			assert_eq!(client.is_evicted(paused), !resume, "{case}");
			assert!(!client.is_evicted(waiting), "{case}");
		}
	}

	/// A lease handed back with a zero window pauses its stream, along with what arrived while it
	/// was out.
	#[test]
	fn a_lease_pauses_what_arrived_while_it_was_out() {
		const WINDOW: u64 = 1000;
		for release in [false, true] {
			let (mut client, [paused, waiting]) = stuck(WINDOW);
			data(&mut client, paused, 0, 0, false);
			let mut pending = Retransmits::default();
			let mut stream = recv(&mut client, &mut pending, paused);
			stream.set_priority(-1);
			let mut lease = stream.lease(0).unwrap();
			lease.set_window(0);
			data(&mut client, paused, 0, WINDOW as usize, false);
			data(&mut client, waiting, 0, WINDOW as usize, false);
			let want = WINDOW as usize + 1;
			assert!(matches!(wait(&mut client, waiting, want), Poll::Pending));
			assert_eq!(client.credit_stats().evicted, 0);

			let mut stream = recv(&mut client, &mut pending, paused);
			match release {
				true => stream.release(lease),
				false => stream.restore(lease),
			}
			client.check_leases();
			assert!(client.is_evicted(paused) && !client.is_evicted(waiting));
		}
	}

	/// A paused reader drains what was granted before the pause, returning its connection credit,
	/// and neither what it takes nor what it waits for earns the stream more.
	#[test]
	fn a_paused_stream_drains_without_new_credit() {
		const WINDOW: u64 = 1000;
		let (mut client, [id, _]) = stuck(WINDOW);
		let initial = client.local_max_data;
		let mut pending = Retransmits::default();
		let mut drain = |client: &mut StreamsState, want| {
			let mut stream = recv(client, &mut pending, id);
			let mut lease = stream.lease(1).unwrap();
			lease.advance(lease.remaining());
			stream.release(lease);
			assert!(stream.try_lease(want).is_pending());
			client.check_leases();
			assert!(!pending.max_stream_data.contains(&id));
		};

		data(&mut client, id, 0, WINDOW as usize, false);
		assert_eq!(set_window(&mut client, id, 0), 2 * WINDOW, "granted already");
		drain(&mut client, 2 * WINDOW as usize);
		assert_eq!(client.local_max_data, initial + WINDOW, "the credit returned");
		data(&mut client, id, WINDOW, WINDOW as usize, false);
		drain(&mut client, 1);
		assert_eq!(set_window(&mut client, id, 0), 0, "drained");

		recv(&mut client, &mut pending, id).set_window(WINDOW);
		assert!(pending.max_stream_data.contains(&id), "resumed");
	}

	/// A paused reader that waits for bytes behind a gap still drains them: retransmitting the gap
	/// spends no credit. Pausing again says it stopped waiting.
	#[test]
	fn a_paused_reader_behind_a_gap_holds_eviction_off() {
		const WINDOW: u64 = 1000;
		let (mut client, [paused, waiting]) = stuck(WINDOW);
		data(&mut client, paused, 100, WINDOW as usize - 100, false);
		set_window(&mut client, paused, 0);
		let mut pending = Retransmits::default();
		recv(&mut client, &mut pending, paused).set_priority(-1);
		assert!(matches!(wait(&mut client, paused, 1), Poll::Pending));
		data(&mut client, waiting, 0, WINDOW as usize, false);
		let want = WINDOW as usize + 1;
		assert!(matches!(wait(&mut client, waiting, want), Poll::Pending));
		assert_eq!(client.credit_stats().evicted, 0);

		set_window(&mut client, paused, 0);
		assert!(client.is_evicted(paused) && !client.is_evicted(waiting));
	}

	/// A close ends a hold on the spent window, which counts up to the close.
	#[test]
	fn close_ends_a_hold() {
		const WINDOW: u64 = 1000;
		let at = |secs| Instant::ZERO.saturating_add(Duration::from_secs(secs));
		let (mut client, ids) = stuck(WINDOW);
		for id in ids {
			data(&mut client, id, 0, WINDOW as usize, false);
		}
		client.observe_credit(at(1), false);
		client.observe_credit(at(3), true);
		client.observe_credit(at(10), true);
		assert_eq!(client.credit_stats().held.readers, Duration::from_secs(2));
	}

	/// An evicted stream whose final size is already known is freed by its reader's stop, which
	/// sends its stream ID credit and no STOP_SENDING, since the peer is done.
	#[test]
	fn evicted_stop_issues_stream_credit() {
		const WINDOW: usize = 1000;
		let mut client = StreamsState::new(
			Side::Client,
			2u32.into(),
			2u32.into(),
			1024 * 1024,
			VarInt::from_u64(2 * WINDOW as u64).unwrap(),
			VarInt::from_u64(2 * WINDOW as u64).unwrap(),
		);
		let [parked, waiting] = [0, 1].map(|index| StreamId::new(Side::Server, Dir::Uni, index));
		data(&mut client, parked, 0, WINDOW / 2, false);
		let mut pending = Retransmits::default();
		recv(&mut client, &mut pending, parked).set_priority(-1);
		assert_eq!(lease(&mut client, parked), WINDOW / 2);
		set_window(&mut client, parked, 0);
		// The rest and the FIN arrive after its reader parked.
		data(&mut client, parked, WINDOW as u64 / 2, WINDOW / 2, true);
		data(&mut client, waiting, 0, WINDOW, false);
		assert_eq!(lease(&mut client, waiting), WINDOW);

		let mut pending = Retransmits::default();
		assert_eq!(
			recv(&mut client, &mut pending, waiting).peek(2 * WINDOW),
			(Poll::Pending, true)
		);
		assert!(client.leased(parked).is_some() && client.is_evicted(parked));
		assert!(!pending.max_stream_id[Dir::Uni as usize], "its reader has yet to hear");

		let pending = stop(&mut client, parked, 0);
		assert!(!client.recv.contains_key(&parked), "freed");
		assert!(pending.max_stream_id[Dir::Uni as usize]);
		assert!(pending.stop_sending.is_empty());
	}

	/// Credit left unadvertised is still credit: the peer is not stuck, it just has not heard.
	#[test]
	fn window_with_credit_is_not_stuck() {
		const WINDOW: u64 = 1000;
		let (mut client, [a, b]) = stuck(WINDOW);
		data(&mut client, a, 0, WINDOW as usize, false);
		data(&mut client, b, 0, WINDOW as usize, false);
		assert_eq!(lease(&mut client, a), WINDOW as usize);
		release(&mut client, a, 1);
		assert!(matches!(wait(&mut client, b, 2000), Poll::Pending));
		assert!(matches!(wait(&mut client, a, 2000), Poll::Pending));
		assert_eq!(client.credit_stats().evicted, 0);
	}

	/// A rank set on a stream read plainly to its end goes with the stream, and a closed stream
	/// takes no rank.
	#[test]
	fn priority_goes_with_a_plainly_read_stream() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		let mut pending = Retransmits::default();
		data(&mut client, id, 0, 10, true);
		recv(&mut client, &mut pending, id).set_priority(1);
		let mut stream = recv(&mut client, &mut pending, id);
		let mut chunks = stream.test_reader();
		assert_eq!(chunks.next(usize::MAX).unwrap().unwrap().len(), 10);
		assert_eq!(chunks.next(usize::MAX), Ok(None));

		assert!(client.leased(id).is_none());

		recv(&mut client, &mut pending, id).set_priority(2);
		assert!(client.leased(id).is_none());
		assert!(!client.recv.contains_key(&id));
	}

	/// A stopped stream stays closed: leasing it again cannot revive it for a second stop.
	#[test]
	fn lease_after_stop_is_closed() {
		let mut client = make(Side::Client);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		data(&mut client, id, 0, 10, true);
		assert_eq!(lease(&mut client, id), 10);
		let mut pending = Retransmits::default();
		assert!(recv(&mut client, &mut pending, id).stop(0u32.into()).is_ok());
		assert_eq!(wait(&mut client, id, 0), Poll::Ready(Err(recv::Error::Closed)));
		assert!(recv(&mut client, &mut pending, id).stop(0u32.into()).is_err());
		assert!(client.leased(id).is_none());
	}

	/// A reset already returned the credit of the data it abandoned, so a stream holding nothing
	/// else frees nothing when evicted: it is passed over, and its reader still sees the reset.
	#[test]
	fn reset_stream_ranks_by_held_credit() {
		const WINDOW: u64 = 1000;
		let (mut client, [waiting, reset_id]) = stuck(WINDOW);
		// Its reader looked and parked, then data it never leased arrives before the reset.
		data(&mut client, reset_id, 0, 1, false);
		assert_eq!(lease(&mut client, reset_id), 1);
		release(&mut client, reset_id, 1);
		set_window(&mut client, reset_id, 0);
		data(&mut client, reset_id, 1, WINDOW as usize - 1, false);
		reset(&mut client, reset_id, WINDOW as u32);

		let room = (client.local_max_data - client.data_recvd) as usize;
		data(&mut client, waiting, 0, room, false);
		assert_eq!(lease(&mut client, waiting), room);
		// One byte taken, so the reader waits for a unit the window can hold.
		let mut pending = Retransmits::default();
		let _ = recv(&mut client, &mut pending, waiting).take(1);
		assert!(matches!(wait(&mut client, waiting, room), Poll::Pending));
		assert_eq!(client.credit_stats().evicted, 1);
		assert_eq!(wait(&mut client, waiting, 1), Poll::Ready(Err(recv::Error::Evicted)));
		assert_eq!(
			wait(&mut client, reset_id, 1),
			Poll::Ready(Err(recv::Error::Reset(0u32.into())))
		);
	}

	/// A reset below what a lease already read and partly took leaves those bytes leased, and
	/// every byte of the final size returns its credit exactly once.
	#[test]
	fn reset_at_below_a_taken_lease_credits_once() {
		let mut client = make(Side::Client);
		let initial = client.local_max_data;
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		data(&mut client, id, 0, 100, false);
		assert_eq!(lease(&mut client, id), 100);
		let mut pending = Retransmits::default();
		assert_eq!(recv(&mut client, &mut pending, id).take(60).len(), 60);

		let _ = client
			.received_reset(reset_at(id, 7, 200, Some(50)), &mut Retransmits::default())
			.unwrap();
		assert_eq!(client.local_max_data, initial + 100, "the abandoned tail");
		assert_eq!(
			wait(&mut client, id, 41),
			Poll::Ready(Err(recv::Error::Truncated(7u32.into())))
		);
		assert_eq!(client.leased(id).unwrap().len(), 40, "read before the reset");

		release(&mut client, id, 0);
		assert_eq!(client.local_max_data, initial + 160);
		let _ = stop(&mut client, id, 0);
		assert_eq!(client.local_max_data, initial + 200);
		assert_eq!(client.credit_stats().leased, 0);
		assert!(!client.recv.contains_key(&id));
	}

	/// Whatever ends a stream's reading or its peer's sending drops its queued MAX_STREAM_DATA,
	/// and a lost one is not queued again.
	#[test]
	fn obsolete_credit_leaves_the_queue() {
		const WINDOW: u64 = 1000;
		for end in ["fin", "reset", "stop", "evict"] {
			let (mut client, [id, other]) = stuck(WINDOW);
			let mut pending = Retransmits::default();
			data(&mut client, id, 0, WINDOW as usize, false);
			let mut stream = recv(&mut client, &mut pending, id);
			assert_eq!(stream.peek(1).0, Poll::Ready(Ok(())));
			let _ = stream.take(WINDOW as usize / 2);
			// A reader waiting for more than the peer may send queues credit
			assert!(stream.peek(2 * WINDOW as usize).0.is_pending());
			assert!(pending.max_stream_data.contains(&id), "{end}");
			assert!(!pending.is_empty(&client));

			match end {
				"fin" => {
					let fin = frame::Stream {
						id,
						offset: WINDOW,
						fin: true,
						data: Bytes::new(),
					};
					client.received(fin, &mut pending).unwrap();
				}
				"reset" => {
					client
						.received_reset(reset_at(id, 7, WINDOW as u32, None), &mut pending)
						.unwrap();
				}
				"stop" => recv(&mut client, &mut pending, id).stop(7u32.into()).unwrap(),
				"evict" => {
					// Spends the rest of the connection window, on a stream its reader waits on
					data(&mut client, other, 0, WINDOW as usize, false);
					recv(&mut client, &mut pending, id).set_priority(-1);
					assert!(
						recv(&mut client, &mut pending, other)
							.peek(2 * WINDOW as usize)
							.0
							.is_pending()
					);
					assert!(client.is_evicted(id));
				}
				_ => unreachable!(),
			}
			assert!(!pending.max_stream_data.contains(&id), "{end}");

			let mut lost = ThinRetransmits::default();
			lost.get_or_create().max_stream_data.insert(id);
			assert!(!pending.requeue(lost, &client), "{end}");
			assert!(!pending.max_stream_data.contains(&id), "{end}");
		}
	}

	/// Finishing, resetting, stopping, or crediting a blocked stream drops its queued
	/// STREAM_DATA_BLOCKED, and a lost one is not queued again, while a RESET_STREAM stays.
	#[test]
	fn obsolete_blocked_leaves_the_queue() {
		for end in ["finish", "reset", "stop", "credit"] {
			let mut server = make(Side::Server);
			server.set_params(&TransportParameters {
				initial_max_streams_uni: 1u32.into(),
				initial_max_data: 1024u32.into(),
				..TransportParameters::default()
			});
			let mut pending = Retransmits::default();
			let id = Streams::new(&mut server, &mut pending, false)
				.open(Dir::Uni, Default::default())
				.unwrap();
			let mut stream = send::Stream::new(id, &mut server, &mut pending, false);
			assert!(stream.try_write(&mut &b"x"[..]).is_pending());
			assert!(stream.pending.stream_data_blocked.contains(&id), "{end}");

			match end {
				"finish" => stream.finish().unwrap(),
				"reset" => stream.reset(0u32.into()).unwrap(),
				"stop" => {
					server.received_stop_sending(id, 0u32.into(), &mut pending).unwrap();
				}
				"credit" => server.received_max_stream_data(id, 1, &mut pending).unwrap(),
				_ => unreachable!(),
			}
			assert!(pending.stream_data_blocked.is_empty(), "{end}");
			assert_eq!(pending.reset_stream.contains_key(&id), end == "reset");
			assert_eq!(pending.is_empty(&server), end != "reset");

			let mut lost = ThinRetransmits::default();
			lost.get_or_create().stream_data_blocked.insert(id);
			assert!(!pending.requeue(lost, &server), "{end}");
			assert!(pending.stream_data_blocked.is_empty(), "{end}");
		}
	}

	/// Growing the window back cancels the debt a shrink left, so the peer is credited once.
	#[test]
	fn shrink_then_grow_credits_once() {
		let mut client = make(Side::Client);
		let initial = client.local_max_data;
		let window = client.receive_window;
		let id = StreamId::new(Side::Server, Dir::Uni, 0);

		client.set_receive_window(VarInt::from_u64(window / 2).unwrap());
		client.set_receive_window(VarInt::from_u64(window).unwrap());
		assert_eq!(client.local_max_data, initial);

		// Debt partly paid by a consume before the window grows back.
		client.set_receive_window(VarInt::from_u64(window / 2).unwrap());
		data(&mut client, id, 0, 20, false);
		assert_eq!(drain(&mut client, id).0, 20);
		assert_eq!(client.local_max_data, initial);
		client.set_receive_window(VarInt::from_u64(window).unwrap());
		assert_eq!(client.local_max_data, initial + 20);
		assert_eq!(client.receive_window_shrink_debt, 0);
	}

	/// A peer that spends each credit an eviction frees on another incomplete unit forces one
	/// eviction per round trip, so each must cost less than a scan of every stream.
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

	/// A lease that fails reports nothing to transmit, so it must not queue anything either:
	/// the frames would wait for an unrelated wake.
	#[test]
	fn failed_lease_queues_nothing() {
		let mut client = StreamsState::new(
			Side::Client,
			2u32.into(),
			2u32.into(),
			1024 * 1024,
			1000u32.into(),
			64u32.into(),
		);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		data(&mut client, id, 0, 64, false);
		let mut pending = Retransmits::default();
		assert_eq!(
			recv(&mut client, &mut pending, id).peek(1001),
			(Poll::Ready(Err(recv::Error::TooLarge)), false)
		);
		assert!(pending.max_stream_data.is_empty());
		let mut stream = recv(&mut client, &mut pending, id);
		let mut leased = stream.lease(0).unwrap();
		leased.advance(64);
		stream.release(leased);
		assert!(
			pending.max_stream_data.contains(&id),
			"taking the bytes returns their credit"
		);

		// Wanting more than the leased bytes left before a reset frees nothing.
		let id = StreamId::new(Side::Server, Dir::Uni, 1);
		data(&mut client, id, 0, 10, false);
		assert_eq!(lease(&mut client, id), 10);
		reset(&mut client, id, 10);
		let mut pending = Retransmits::default();
		assert_eq!(
			recv(&mut client, &mut pending, id).peek(11),
			(Poll::Ready(Err(recv::Error::Truncated(0u32.into()))), false)
		);
		assert!(!pending.max_stream_id[Dir::Uni as usize]);
		assert_eq!(
			recv(&mut client, &mut pending, id).received_reset(),
			Ok(Some(0u32.into())),
			"a truncated lease keeps the stream readable"
		);
		let pending = stop(&mut client, id, 0);
		assert!(pending.max_stream_id[Dir::Uni as usize], "the stop frees it");
		assert!(pending.stop_sending.is_empty(), "the peer already reset it");

		// A read with nothing left before the reset frees the stream, and reports the stream
		// credit that queues.
		let mut client = StreamsState::new(
			Side::Client,
			2u32.into(),
			2u32.into(),
			1024 * 1024,
			1000u32.into(),
			64u32.into(),
		);
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		data(&mut client, id, 0, 10, false);
		reset(&mut client, id, 10);
		let mut pending = Retransmits::default();
		assert_eq!(
			recv(&mut client, &mut pending, id).peek(1),
			(Poll::Ready(Err(recv::Error::Reset(0u32.into()))), true)
		);
		assert!(!client.recv.contains_key(&id), "the read frees it");
		assert!(pending.max_stream_id[Dir::Uni as usize]);
	}

	/// A read reaching a reset frees the stream, so the credit its lease still held is announced
	/// then: nothing is left to release or stop that could announce it later. Observing the reset
	/// first frees nothing.
	#[test]
	fn read_reset_announces_leased_credit() {
		let mut client = make(Side::Client);
		let initial = client.local_max_data;
		let len = (client.receive_window / 8) as usize;
		let id = StreamId::new(Side::Server, Dir::Uni, 0);
		data(&mut client, id, 0, len, false);
		assert_eq!(lease(&mut client, id), len);
		reset(&mut client, id, len as u32);
		assert_eq!(client.credit_stats().leased, len as u64);

		let mut pending = Retransmits::default();
		assert_eq!(
			recv(&mut client, &mut pending, id).received_reset(),
			Ok(Some(0u32.into()))
		);
		recv(&mut client, &mut pending, id).advance(len);
		assert_eq!(
			recv(&mut client, &mut pending, id).received_reset(),
			Ok(Some(0u32.into()))
		);
		assert_eq!(client.credit_stats().leased, len as u64);
		assert!(!pending.max_data);
		assert_eq!(
			recv(&mut client, &mut pending, id).peek(1).0,
			Poll::Ready(Err(recv::Error::Reset(0u32.into())))
		);
		assert_eq!(
			recv(&mut client, &mut pending, id).received_reset(),
			Err(recv::Error::Closed)
		);
		client.check_leases();
		assert_eq!(client.local_max_data, initial + len as u64);
		assert!(pending.max_data);
	}

	/// An evicted stream tells the peer once, when its reader stops it, and frees its stream ID
	/// once its final size is known too, whichever comes first.
	#[test]
	fn evicted_stop_and_fin_tell_the_peer_once() {
		const WINDOW: u64 = 1000;
		for fin_first in [false, true] {
			let mut client = StreamsState::new(
				Side::Client,
				2u32.into(),
				2u32.into(),
				1024 * 1024,
				VarInt::from_u64(WINDOW).unwrap(),
				VarInt::from_u64(2 * WINDOW).unwrap(),
			);
			let id = StreamId::new(Side::Server, Dir::Uni, 0);
			data(&mut client, id, 0, WINDOW as usize, false);
			assert_eq!(lease(&mut client, id), WINDOW as usize);
			let mut pending = Retransmits::default();
			let _ = recv(&mut client, &mut pending, id).take(1);
			assert!(matches!(wait(&mut client, id, WINDOW as usize), Poll::Pending));
			assert_eq!(wait(&mut client, id, 1), Poll::Ready(Err(recv::Error::Evicted)));

			let mut frames = Retransmits::default();
			if fin_first {
				data(&mut client, id, WINDOW, 10, true);
				client.queue_max_stream_id(&mut frames);
			}
			frames.merge(stop(&mut client, id, 7));
			if !fin_first {
				data(&mut client, id, WINDOW, 10, true);
			}
			client.stop_sending_acked(id);
			client.queue_max_stream_id(&mut frames);
			frames.merge(stop(&mut client, id, 7));

			let expected = usize::from(!fin_first);
			assert_eq!(frames.stop_sending.len(), expected, "fin_first: {fin_first}");
			assert!(frames.max_stream_id[Dir::Uni as usize], "fin_first: {fin_first}");
			assert!(!client.recv.contains_key(&id));
			assert_eq!(client.credit_stats().leased, 0);
		}
	}

	/// Evicting a stream whose FIN arrived out of order with a missing gap before FIN still
	/// emits STOP_SENDING when stopped, because the sender has not finished transmitting.
	#[test]
	fn evicted_stop_with_reordered_fin_gap_still_sends_stop_sending() {
		const WINDOW: u64 = 1000;
		let (mut client, [low, high]) = stuck(WINDOW);
		// Low receives 0..900 and a reordered FIN at 950..1000, leaving gap 900..950 before FIN.
		data(&mut client, low, 0, 900, false);
		data(&mut client, low, 950, 50, true);
		// High fills the rest of the 2*WINDOW receive window.
		data(&mut client, high, 0, WINDOW as usize, false);
		let mut pending = Retransmits::default();
		recv(&mut client, &mut pending, low).set_priority(-1);
		recv(&mut client, &mut pending, high).set_priority(1);
		assert_eq!(lease(&mut client, low), 900);
		set_window(&mut client, low, 0);
		assert_eq!(lease(&mut client, high), WINDOW as usize);
		assert!(matches!(wait(&mut client, high, 2000), Poll::Pending));
		assert_eq!(wait(&mut client, low, 1), Poll::Ready(Err(recv::Error::Evicted)));

		let frames = stop(&mut client, low, 7);
		assert_eq!(
			frames.stop_sending.len(),
			1,
			"reordered FIN with an unreceived gap must still send STOP_SENDING"
		);
	}

	/// A group token indexes its own connection's schedule, so another connection refuses it
	/// rather than reach whichever of its own groups shares the index.
	#[test]
	#[should_panic(expected = "send group used on another connection")]
	fn send_group_from_another_connection() {
		let mut a = make(Side::Client);
		let mut b = make(Side::Client);
		let group = send::Groups { state: &mut a }.open(0);
		let _other = send::Groups { state: &mut b }.open(0);
		send::Groups { state: &mut b }.set_priority(&group, 1);
	}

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

	#[test]
	fn stream_control_rejects_invalid_send_streams() {
		for (id, expected) in [
			(
				StreamId::new(Side::Client, Dir::Uni, 1 << 40),
				TransportErrorCode::STREAM_LIMIT_ERROR,
			),
			(
				StreamId::new(Side::Client, Dir::Bi, 1 << 40),
				TransportErrorCode::STREAM_LIMIT_ERROR,
			),
			(
				StreamId::new(Side::Client, Dir::Uni, 0),
				TransportErrorCode::STREAM_STATE_ERROR,
			),
			(
				StreamId::new(Side::Server, Dir::Uni, 0),
				TransportErrorCode::STREAM_STATE_ERROR,
			),
		] {
			let mut server = make(Side::Server);
			let result = server.received_max_stream_data(id, 1, &mut Retransmits::default());
			assert_eq!(result.map_err(|e| e.code), Err(expected), "MAX_STREAM_DATA {id:?}");
			let result = server.received_stop_sending(id, 0u32.into(), &mut Retransmits::default());
			assert_eq!(result.map_err(|e| e.code), Err(expected), "STOP_SENDING {id:?}");
		}
	}

	#[test]
	fn stream_limit_checked_against_announced_value() {
		let mut client = make(Side::Client);
		client.set_max_concurrent(Dir::Bi, 256u32.into());
		let id = StreamId::new(Side::Server, Dir::Bi, 200);

		// Raised locally, but no MAX_STREAMS has told the peer yet
		let frame = || frame::Stream {
			id,
			offset: 0,
			fin: false,
			data: Bytes::from_static(b"x"),
		};
		assert_eq!(
			client
				.received(frame(), &mut Retransmits::default())
				.map_err(|e| e.code),
			Err(TransportErrorCode::STREAM_LIMIT_ERROR),
		);
		assert_eq!(
			client
				.received_stop_sending(id, 0u32.into(), &mut Retransmits::default())
				.map_err(|e| e.code),
			Err(TransportErrorCode::STREAM_LIMIT_ERROR),
		);
		assert_eq!(
			client
				.received_max_stream_data(id, 1, &mut Retransmits::default())
				.map_err(|e| e.code),
			Err(TransportErrorCode::STREAM_LIMIT_ERROR),
		);

		let mut pending = Retransmits::default();
		assert!(client.queue_max_stream_id(&mut pending));
		let mut buf = Vec::new();
		client.write_control_frames(
			&mut buf,
			&mut pending,
			&mut ThinRetransmits::default(),
			&mut FrameStats::default(),
			1200,
		);
		assert!(!buf.is_empty());

		assert_eq!(
			client.received_max_stream_data(id, 1, &mut Retransmits::default()),
			Ok(())
		);
		assert!(
			client
				.received_stop_sending(id, 0u32.into(), &mut Retransmits::default())
				.is_ok()
		);
		assert!(client.received(frame(), &mut Retransmits::default()).is_ok());
	}

	/// A stream window as large as a varint, added to what the reader took, still encodes.
	#[test]
	fn max_stream_data_stays_a_varint() {
		let mut server = StreamsState::new(
			Side::Server,
			1u32.into(),
			1u32.into(),
			1024 * 1024,
			VarInt::MAX,
			VarInt::MAX,
		);
		let id = StreamId::new(Side::Client, Dir::Uni, 0);
		data(&mut server, id, 0, 1, false);
		assert_eq!(
			Streams::new(&mut server, &mut Retransmits::default(), false).accept(Dir::Uni),
			Some(id)
		);
		let mut pending = Retransmits::default();
		let mut stream = recv(&mut server, &mut pending, id);
		let mut chunks = stream.test_reader();
		assert_eq!(chunks.next(1).unwrap().unwrap().len(), 1);

		pending.max_stream_data.insert(id);
		server.write_control_frames(
			&mut Vec::new(),
			&mut pending,
			&mut ThinRetransmits::default(),
			&mut FrameStats::default(),
			1200,
		);
		let rs = server.recv[&id].as_ref().unwrap();
		assert_eq!(
			rs.max_stream_data(VarInt::MAX.into_inner()),
			(VarInt::MAX.into_inner(), false)
		);
	}

	/// Streams the peer frees never raise MAX_STREAMS past the 2^60 a peer accepts.
	#[test]
	fn max_streams_stays_under_the_stream_count_cap() {
		let cap = VarInt::from_u64(MAX_STREAM_COUNT).unwrap();
		let mut server = StreamsState::new(Side::Server, cap, cap, 1024 * 1024, VarInt::MAX, VarInt::MAX);
		let mut pending = Retransmits::default();
		for index in 0..2 {
			let id = StreamId::new(Side::Client, Dir::Uni, index);
			data(&mut server, id, 0, 1, true);
			assert_eq!(
				Streams::new(&mut server, &mut Retransmits::default(), false).accept(Dir::Uni),
				Some(id)
			);
			let mut stream = recv(&mut server, &mut pending, id);
			let mut chunks = stream.test_reader();
			assert_eq!(chunks.next(1).unwrap().unwrap().len(), 1);
			assert!(chunks.next(1).unwrap().is_none());
		}
		assert_eq!(server.max_remote[Dir::Uni as usize], MAX_STREAM_COUNT);
	}

	/// A capped peer that sends past the paced credit, as if the larger window were granted, is
	/// a flow control violation, not a burst to absorb.
	#[test]
	fn sending_past_paced_credit_is_a_flow_control_error() {
		let mut server = StreamsState::new(
			Side::Server,
			128u32.into(),
			128u32.into(),
			1024 * 1024,
			1000u32.into(),
			(1024 * 1024u32).into(),
		);
		let rate = std::num::NonZeroU64::new(1000).unwrap();
		let _ = server.set_receive_rate(Rate::BytesPerSecond(rate));
		assert!(!server.set_receive_window((1024 * 1024u32).into()));
		assert_eq!(server.local_max_data, 1000, "the window opened past one burst");

		let id = StreamId::new(Side::Client, Dir::Uni, 0);
		let frame = |offset: u64, len: usize| frame::Stream {
			id,
			offset,
			fin: false,
			data: Bytes::from(vec![0; len]),
		};
		let _ = server.received(frame(0, 1000), &mut Retransmits::default()).unwrap();
		assert_eq!(
			server
				.received(frame(1000, 1), &mut Retransmits::default())
				.unwrap_err()
				.code,
			TransportErrorCode::FLOW_CONTROL_ERROR
		);
	}
}
