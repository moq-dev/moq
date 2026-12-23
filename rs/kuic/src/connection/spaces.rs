use std::{
	cmp,
	collections::{BTreeMap, BTreeSet, VecDeque},
	mem,
	ops::{Index, IndexMut, Range},
};

use rand::{Rng, RngExt};
use tinyvec::TinyVec;
use tracing::trace;

use super::assembler::Assembler;
use super::lost_packets::LostPackets;
use super::sent_packets::SentPackets;
use crate::{
	Dir, Duration, Instant, SocketAddr, StreamId, TransportError, VarInt, cid_queue::CidQueue, congestion,
	connection::StreamsState, crypto::Keys, frame, packet::SpaceId, path::Id as PathId, range_set::ArrayRangeSet,
	shared::IssuedCid,
};

/// What a connection keeps per encryption level, whatever path its packets take
pub(super) struct PacketSpace {
	pub(super) crypto: Option<Keys>,
	/// Data to send
	pub(super) pending: Retransmits,
	/// Incoming cryptographic handshake stream
	pub(super) crypto_stream: Assembler,
	/// Current offset of outgoing cryptographic handshake stream
	pub(super) crypto_offset: u64,
	/// Number of packet numbers taken in the current key phase, a skipped one included
	pub(super) sent_with_keys: u64,
}

impl PacketSpace {
	/// The bytes a 1-RTT packet spends on its header and AEAD tag, with this space's keys, a
	/// `cid_len`-byte connection ID, and a `pn_len`-byte packet number
	pub(super) fn overhead_1rtt(&self, cid_len: usize, pn_len: usize) -> usize {
		// All supported cipher suites use 16-byte tags before negotiation chooses one.
		let tag_len = self.crypto.as_ref().map_or(16, |keys| keys.packet.local.tag_len());
		// 1 byte for flags
		1 + cid_len + pn_len + tag_len
	}

	pub(super) const fn new() -> Self {
		Self {
			crypto: None,
			pending: Retransmits::new(),
			crypto_stream: Assembler::new(),
			crypto_offset: 0,
			sent_with_keys: 0,
		}
	}

	/// Drop the keys and the buffers only sending and receiving here used
	pub(super) fn discard(&mut self) {
		self.crypto = None;
		self.pending = Retransmits::default();
		self.crypto_stream = Assembler::new();
	}

	/// Whether `numbers` has something to send here: ACKs, or anything ack-eliciting
	pub(super) fn can_send(&mut self, numbers: &NumberSpace, streams: &StreamsState) -> SendableFrames {
		let acks = numbers.pending_acks.can_send();
		let pending = !self.pending.is_empty(streams);
		// Checked first, as this runs for every packet and dropping even empty queues adds up
		// (counted: `send_write_counted` runs 3% more instructions without the check)
		if !pending && self.pending.retains_capacity() {
			// Drop drained queue capacity, which would otherwise stay until more traffic arrives
			self.pending = Retransmits::default();
		}
		let other = pending || numbers.ping_pending || numbers.immediate_ack_pending;

		SendableFrames { acks, other }
	}

	/// Outgoing CRYPTO frames the peer has not acknowledged: those in flight, then those queued.
	pub(super) fn unacked_crypto<'a>(&'a self, numbers: &'a NumberSpace) -> impl Iterator<Item = &'a frame::Crypto> {
		numbers
			.sent_packets
			.range(..)
			.filter_map(|(_, packet)| packet.retransmits.get())
			.flat_map(|retransmits| &retransmits.crypto)
			.chain(&self.pending.crypto)
	}
}

/// A connection's packet spaces: the 1-RTT one inline, the handshake's boxed and freed once both
/// are discarded
///
/// A freed space reads as an empty one, as a discarded space does, and only [`Self::get_mut`]
/// changes a handshake space, so no write can reach a freed one.
pub(super) struct PacketSpaces {
	/// The 1-RTT space, kept for the connection's life
	pub(super) data: PacketSpace,
	/// Initial and Handshake, until both are discarded
	handshake: Option<Box<[PacketSpace; 2]>>,
}

impl PacketSpaces {
	/// A new connection's, which starts with `initial`
	pub(super) fn new(initial: PacketSpace) -> Self {
		Self {
			data: PacketSpace::new(),
			handshake: Some(Box::new([initial, PacketSpace::new()])),
		}
	}

	/// `space` to change, unless it was freed with the handshake
	#[inline]
	pub(super) fn get_mut(&mut self, space: SpaceId) -> Option<&mut PacketSpace> {
		match space {
			SpaceId::Data => Some(&mut self.data),
			_ => self.handshake.as_deref_mut().map(|spaces| &mut spaces[space as usize]),
		}
	}

	/// Free the handshake's spaces, once both are discarded
	pub(super) fn end_handshake(&mut self) {
		self.handshake = None;
	}

	/// Whether the handshake's spaces are still held
	#[cfg(test)]
	pub(super) fn holds_handshake(&self) -> bool {
		self.handshake.is_some()
	}
}

impl Index<SpaceId> for PacketSpaces {
	type Output = PacketSpace;
	#[inline]
	fn index(&self, space: SpaceId) -> &PacketSpace {
		/// What a freed space reads as: no keys, nothing queued or received
		static FREED: PacketSpace = PacketSpace::new();
		match (space, &self.handshake) {
			(SpaceId::Data, _) => &self.data,
			(_, Some(spaces)) => &spaces[space as usize],
			(_, None) => &FREED,
		}
	}
}

/// One path's packet number space at one encryption level: what it sent and received
pub(crate) struct NumberSpace {
	pub(super) dedup: Dedup,
	/// Highest received packet number
	pub(super) rx_packet: u64,

	/// Packet numbers to acknowledge
	pub(super) pending_acks: PendingAcks,

	/// The packet number of the next packet that will be sent, if any. In the Data space, the
	/// packet number stored here is sometimes skipped by [`PacketNumberFilter`] logic.
	pub(super) next_packet_number: u64,
	/// The largest packet number the remote peer acknowledged in an ACK frame.
	pub(super) largest_acked_packet: Option<u64>,
	pub(super) largest_acked_packet_sent: Instant,
	/// Transmitted but not acked
	pub(super) sent_packets: SentPackets,
	/// Packets that were deemed lost
	pub(super) lost_packets: LostPackets,
	/// Number of explicit congestion notification codepoints seen on incoming packets
	pub(super) ecn_counters: frame::EcnCounts,
	/// Recent ECN counters sent by the peer in ACK frames
	///
	/// Updated (and inspected) whenever we receive an ACK with a new highest acked packet
	/// number. Stored per-space to simplify verification, which would otherwise have difficulty
	/// distinguishing between ECN bleaching and counts having been updated by a near-simultaneous
	/// ACK already processed in another space.
	pub(super) ecn_feedback: frame::EcnCounts,
	/// The highest CE count reported by an ACK of a packet sent marked on an earlier path. Such a
	/// packet's mark is counted by then, so only CE marks up to this count may be that path's.
	/// An ACK of a packet sent before `controller_since` bounds it the same way, so the marks of
	/// packets an earlier controller sent never reach the one running the path now.
	pub(super) ecn_prior_ce: u64,
	/// Packets sent marked on an earlier path, or before `controller_since`, that were forgotten
	/// unacknowledged, so whose marks may yet raise the peer's counts
	pub(super) ecn_prior_forgotten: u64,
	/// The marked packets the peer's counts are known to hold: those it acknowledged, and those
	/// forgotten that its counts showed it received
	pub(super) ecn_accounted: u64,
	/// The first packet number sent under the path's current congestion controllers, zero unless
	/// swapped (`Path::rebuild_congestion`)
	pub(super) controller_since: u64,

	/// The time the most recently sent retransmittable packet was sent.
	pub(super) time_of_last_ack_eliciting_packet: Option<Instant>,
	/// The time at which the earliest sent packet in this space will be considered lost based on
	/// exceeding the reordering window in time. Only set for packets numbered prior to a packet
	/// that has been acknowledged.
	pub(super) loss_time: Option<Instant>,
	/// Number of tail loss probes to send
	pub(super) loss_probes: u32,
	pub(super) ping_pending: bool,
	pub(super) immediate_ack_pending: bool,
}

// The ACK's walk over the sent history lives in one body out of line, which both routes call:
// inlined into each route's caller, the history's range walk would get a second caller too, and
// LLVM would move it out of line for the one-path route, which inlined it as its only caller.
// Loss detection does the same in `connection::detect_lost_packets`.
impl NumberSpace {
	/// Add the packets `ack` newly acknowledges in this space, `space`, to `newly_acked`, refusing
	/// one `filter` skipped
	///
	/// Filled in place rather than returned, which would copy the whole set out per ACK. An ACK
	/// lists its ranges from the highest down, so they are walked in reverse: every packet then
	/// goes at the end of the set, and the ACK costs its ranges plus the packets they cover.
	#[inline(never)]
	pub(super) fn newly_acked(
		&self,
		filter: &PacketNumberFilter,
		space: SpaceId,
		ack: &frame::Ack,
		newly_acked: &mut ArrayRangeSet,
	) -> Result<(), TransportError> {
		// Avoid DoS from unreasonably huge ack ranges by filtering out just the new acks.
		let mut ranges = TinyVec::<[(u64, u64); 4]>::new();
		for range in ack.iter() {
			filter.check_ack(space, range.clone())?;
			ranges.push(range.into_inner());
		}
		for &(start, end) in ranges.iter().rev() {
			for (pn, _) in self.sent_packets.range(start..=end) {
				debug_assert!(newly_acked.max().is_none_or(|max| max < pn), "packets must ascend");
				newly_acked.insert_one(pn);
			}
		}
		Ok(())
	}

	pub(super) fn new(now: Instant) -> Self {
		Self {
			dedup: Dedup::new(),
			rx_packet: 0,

			pending_acks: PendingAcks::new(),

			next_packet_number: 0,
			largest_acked_packet: None,
			largest_acked_packet_sent: now,
			sent_packets: SentPackets::default(),
			lost_packets: LostPackets::default(),
			ecn_counters: frame::EcnCounts::ZERO,
			ecn_feedback: frame::EcnCounts::ZERO,
			ecn_prior_ce: 0,
			ecn_prior_forgotten: 0,
			ecn_accounted: 0,
			controller_since: 0,

			time_of_last_ack_eliciting_packet: None,
			loss_time: None,
			loss_probes: 0,
			ping_pending: false,
			immediate_ack_pending: false,
		}
	}

	/// Drop what only sending and receiving here used, returning the packets still in flight.
	/// What later checks read, such as whether the peer acknowledged anything here, stays.
	pub(super) fn discard(&mut self) -> SentPackets {
		self.time_of_last_ack_eliciting_packet = None;
		self.loss_time = None;
		// Its probes can never be sent, and one left owed would read as a probe in flight
		self.loss_probes = 0;
		self.pending_acks = PendingAcks::new();
		self.lost_packets = LostPackets::default();
		mem::take(&mut self.sent_packets)
	}

	/// Queue data for a tail loss probe (or anti-amplification deadlock prevention) packet, taking
	/// what it retransmits into `pending` when its path carries `data`
	///
	/// Probes are sent similarly to normal packets when an expected ACK has not arrived. We never
	/// deem a packet lost until we receive an ACK that should have included it, but if a trailing
	/// run of packets (or their ACKs) are lost, this might not happen in a timely fashion. We send
	/// probe packets to force an ACK, and exempt them from congestion control to prevent a deadlock
	/// when the congestion window is filled with lost tail packets.
	///
	/// We prefer to send new data, to make the most efficient use of bandwidth. If there's no data
	/// waiting to be sent, then we retransmit in-flight data to reduce odds of loss. If there's no
	/// in-flight data either, we're probably a client guarding against a handshake
	/// anti-amplification deadlock and we just make something up.
	pub(super) fn maybe_queue_probe(
		&mut self,
		pending: &mut Retransmits,
		request_immediate_ack: bool,
		has_ack_eliciting_data: bool,
		data: bool,
		streams: &mut StreamsState,
	) {
		if self.loss_probes == 0 {
			return;
		}

		if request_immediate_ack {
			// The probe should be ACKed without delay (should only be used in the Data space and
			// when the peer supports the acknowledgement frequency extension)
			self.immediate_ack_pending = true;
		}

		// A path that carries no data has none to probe with, so it probes with a PING
		if !data {
			if !self.immediate_ack_pending {
				self.ping_pending = true;
			}
			return;
		}

		if !pending.is_empty(streams) {
			// There's real data to send here, no need to make something up
			return;
		}

		if has_ack_eliciting_data {
			// A fitting DATAGRAM is held outside `pending` until packet assembly, but it
			// still makes the probe ack-eliciting without a fallback frame.
			return;
		}

		// Retransmit the control frames of the oldest in-flight packets that have any, one packet's
		// for each probe owed, ahead of the STREAM data that fills the rest. One call can queue
		// probes for a whole batch, so taking only the oldest would let a STREAM replay too large
		// for one probe crowd a later lost MAX_DATA out of the next.
		let mut taken = 0;
		for packet in self.sent_packets.values_mut(0) {
			if taken == self.loss_probes {
				break;
			}
			// Remove retransmitted data from the old packet so we don't end up retransmitting
			// it *again* even if the copy we're sending now gets acknowledged.
			taken += u32::from(pending.requeue(mem::take(&mut packet.retransmits), streams));
		}
		let mut queued = taken > 0;

		// STREAM frames stay on the packet, so an ACK of either copy credits the data, and a later
		// loss of the original resends only what neither ACK covered. A probe of only a PING leaves
		// recovery to an ACK of it, which loss can withhold for many backed-off PTOs while this copy
		// would have delivered the data. Nothing queues when every frame was acknowledged or its
		// stream reset.
		for (_, packet) in self.sent_packets.range(..) {
			let mut resent = false;
			for frame in packet.stream_frames.iter() {
				resent |= streams.retransmit(frame.clone());
			}
			if resent {
				queued = true;
				break;
			}
		}
		if queued {
			return;
		}

		// Nothing new to send and nothing to retransmit, so fall back on a ping. This should only
		// happen in rare cases during the handshake when the server becomes blocked by
		// anti-amplification.
		if !self.immediate_ack_pending {
			self.ping_pending = true;
		}
	}

	/// Queue what is in flight here numbered `from` or above to go out again, on whichever path
	/// carries data next: retransmittable frames move to `pending`, and STREAM data is queued again
	/// while it stays on its packet, so an ACK of either copy credits it
	pub(super) fn resend_in_flight(&mut self, from: u64, pending: &mut Retransmits, streams: &mut StreamsState) {
		for packet in self.sent_packets.values_mut(from) {
			pending.requeue(mem::take(&mut packet.retransmits), streams);
			if !packet.bandwidth_probe {
				for frame in packet.stream_frames.iter() {
					streams.retransmit(frame.clone());
				}
			}
		}
	}

	/// Get the next outgoing packet number in this space
	///
	/// In the Data space, the connection's [`PacketNumberFilter`] must be used rather than calling
	/// this directly.
	pub(super) fn get_tx_number(&mut self) -> u64 {
		// TODO: Handle packet number overflow gracefully
		assert!(self.next_packet_number < 2u64.pow(62));
		let x = self.next_packet_number;
		self.next_packet_number += 1;
		x
	}

	/// Records that an ACK carrying `ecn` acknowledged a packet sent marked on an earlier path.
	///
	/// Its counts bound where that packet's mark can show up, whether or not the ACK is read for
	/// ECN, so nothing outlives it to hide a later increase. An ACK without counts bounds nothing;
	/// a peer that drops them has ECN turned off by its next ACK of this path's marked packets.
	pub(super) fn on_prior_path_acked(&mut self, ecn: Option<frame::EcnCounts>) {
		if let Some(ecn) = ecn {
			self.ecn_prior_ce = self.ecn_prior_ce.max(ecn.ce);
		}
	}

	/// Bounds the marks of the packets counted in `ecn_prior_forgotten` as `on_prior_path_acked`
	/// does, given an ACK carrying `ecn` whose packets `ecn_accounted` holds.
	///
	/// No packet number says that the peer received a forgotten packet, but its counts do, by
	/// exceeding the packets known to be in them. Each forgotten packet explains one such count, so
	/// what they excuse is bounded however long they stay unheard of.
	#[cold]
	#[inline(never)]
	pub(super) fn on_forgotten_marks(&mut self, ecn: Option<frame::EcnCounts>) {
		let Some(counts) = ecn else {
			return;
		};
		let total = counts.ect0.saturating_add(counts.ect1).saturating_add(counts.ce);
		let unexplained = total.saturating_sub(self.ecn_accounted);
		if unexplained > 0 {
			self.ecn_accounted = total;
			self.ecn_prior_forgotten = self.ecn_prior_forgotten.saturating_sub(unexplained);
			self.on_prior_path_acked(ecn);
		}
	}

	/// Verifies sanity of an ECN block and returns whether congestion was encountered.
	pub(super) fn detect_ecn(&mut self, newly_acked: u64, ecn: frame::EcnCounts) -> Result<bool, &'static str> {
		let ect0_increase = ecn
			.ect0
			.checked_sub(self.ecn_feedback.ect0)
			.ok_or("peer ECT(0) count regression")?;
		let ect1_increase = ecn
			.ect1
			.checked_sub(self.ecn_feedback.ect1)
			.ok_or("peer ECT(1) count regression")?;
		let ce_increase = ecn
			.ce
			.checked_sub(self.ecn_feedback.ce)
			.ok_or("peer CE count regression")?;
		let total_increase = ect0_increase + ect1_increase + ce_increase;
		if total_increase < newly_acked {
			return Err("ECN bleaching");
		}
		if (ect0_increase + ce_increase) < newly_acked || ect1_increase != 0 {
			return Err("ECN corruption");
		}
		// If total_increase > newly_acked (which happens when ACKs are lost), this is required by
		// the draft so that long-term drift does not occur. If =, then the only question is whether
		// to count CE packets as CE or ECT0. Recording them as CE is more consistent and keeps the
		// congestion check obvious.
		self.ecn_feedback = ecn;
		Ok(ce_increase != 0)
	}

	/// Whether any congestion-controlled packets in this space are not yet acknowledged or lost
	pub(super) fn has_in_flight(&self) -> bool {
		self.sent_packets.has_in_flight()
	}
}

/// A path's packet number spaces: its own 1-RTT space, and on path 0 the handshake's too, boxed
/// and freed once both are discarded
pub(crate) struct Spaces {
	/// The 1-RTT space, kept for the path's life
	pub(super) data: NumberSpace,
	/// Initial and Handshake, which only path 0 has, and only until both are discarded
	handshake: Option<Box<[NumberSpace; 2]>>,
}

impl Spaces {
	/// Another path's, which runs no handshake
	pub(super) fn new(now: Instant) -> Self {
		Self {
			data: NumberSpace::new(now),
			handshake: None,
		}
	}

	/// Path 0's at the start, with the handshake's spaces
	pub(super) fn with_handshake(now: Instant) -> Self {
		Self {
			data: NumberSpace::new(now),
			handshake: Some(Box::new([NumberSpace::new(now), NumberSpace::new(now)])),
		}
	}

	/// `space`, unless the path no longer has it
	#[inline]
	pub(super) fn get(&self, space: SpaceId) -> Option<&NumberSpace> {
		match space {
			SpaceId::Data => Some(&self.data),
			_ => self.handshake.as_ref().map(|spaces| &spaces[space as usize]),
		}
	}

	/// The Initial and Handshake spaces, while the path has them
	#[inline]
	pub(super) fn handshake(&self) -> Option<(&NumberSpace, &NumberSpace)> {
		let [initial, handshake] = self.handshake.as_deref()?;
		Some((initial, handshake))
	}

	/// [`Self::handshake`] to change
	pub(super) fn handshake_mut(&mut self) -> Option<(&mut NumberSpace, &mut NumberSpace)> {
		let [initial, handshake] = self.handshake.as_deref_mut()?;
		Some((initial, handshake))
	}

	/// Free the handshake's spaces, once both are discarded
	pub(super) fn end_handshake(&mut self) {
		self.handshake = None;
	}

	/// Whether the path has `space`
	#[inline]
	pub(super) fn has(&self, space: SpaceId) -> bool {
		space == SpaceId::Data || self.handshake.is_some()
	}

	/// Each space the path has, in `SpaceId` order
	#[inline]
	pub(super) fn held(&self) -> impl Iterator<Item = (SpaceId, &NumberSpace)> {
		let (initial, handshake) = match self.handshake.as_deref() {
			Some([initial, handshake]) => (Some(initial), Some(handshake)),
			None => (None, None),
		};
		[
			(SpaceId::Initial, initial),
			(SpaceId::Handshake, handshake),
			(SpaceId::Data, Some(&self.data)),
		]
		.into_iter()
		.filter_map(|(id, space)| Some((id, space?)))
	}
}

impl Index<SpaceId> for Spaces {
	type Output = NumberSpace;
	#[inline]
	fn index(&self, space: SpaceId) -> &NumberSpace {
		match space {
			SpaceId::Data => &self.data,
			_ => &self.handshake.as_ref().expect("only path 0 runs the handshake")[space as usize],
		}
	}
}

impl IndexMut<SpaceId> for Spaces {
	#[inline]
	fn index_mut(&mut self, space: SpaceId) -> &mut NumberSpace {
		match space {
			SpaceId::Data => &mut self.data,
			_ => &mut self.handshake.as_mut().expect("only path 0 runs the handshake")[space as usize],
		}
	}
}

/// Represents one or more packets subject to retransmission
#[derive(Debug, Clone)]
pub(super) struct SentPacket {
	/// [`PathData::generation`](super::PathData::generation) of the path on which this packet was sent
	pub(super) path_generation: u64,
	/// The time the packet was sent.
	pub(super) time_sent: Instant,
	/// The number of bytes sent in the packet, not including UDP or IP overhead, but including QUIC
	/// framing overhead. Zero if this packet is not counted towards congestion control, i.e. not an
	/// "in flight" packet.
	pub(super) size: u16,
	/// Whether an acknowledgement is expected directly in response to this packet.
	pub(super) ack_eliciting: bool,
	/// The congestion controller's state for this packet, if it counts toward congestion control
	/// and the controller that sent it still runs the path
	pub(super) congestion: Option<congestion::Packet>,
	/// The largest packet number acknowledged by this packet
	pub(super) largest_acked: Option<u64>,
	/// Data which needs to be retransmitted in case the packet is lost.
	/// The data is boxed to minimize `SentPacket` size for the typical case of
	/// packets only containing ACKs and STREAM frames.
	pub(super) retransmits: ThinRetransmits,
	/// Metadata for stream frames in a packet
	///
	/// The actual application data is stored with the stream state.
	pub(super) stream_frames: frame::StreamMetaVec,
	/// Whether `stream_frames` only resend data in flight in other packets, to probe for
	/// bandwidth, so they are not retransmitted when lost
	pub(super) bandwidth_probe: bool,
	/// Whether it was sent marked ECT(0), so its acknowledgement must raise the peer's ECN counts
	pub(super) ecn: bool,
}

/// Retransmittable data queue
#[derive(Debug, Default, Clone)]
pub(crate) struct Retransmits {
	pub(super) max_data: bool,
	pub(super) data_blocked: bool,
	pub(super) max_stream_id: [bool; 2],
	pub(super) streams_blocked: [bool; 2],
	/// Each reset stream with the Reliable Size it delivers when its reset frame was sent
	///
	/// Every ID queued to send in this and the two sets of IDs below is sendable: what makes its
	/// frame obsolete removes it. A sent packet's record may outlive that, so
	/// [`Self::requeue`] filters it.
	pub(super) reset_stream: BTreeMap<StreamId, u64>,
	/// Each stream's one STOP_SENDING, whose stream stays until it is acknowledged
	pub(super) stop_sending: Vec<frame::StopSending>,
	pub(super) max_stream_data: BTreeSet<StreamId>,
	pub(super) stream_data_blocked: BTreeSet<StreamId>,
	pub(super) crypto: VecDeque<frame::Crypto>,
	pub(super) new_cids: Vec<IssuedCid>,
	/// Each retired remote CID, by its path and sequence number, once each however often a stale
	/// NEW_CONNECTION_ID or a lost packet queues it again
	pub(super) retire_cids: Vec<(PathId, u64)>,
	pub(super) ack_frequency: bool,
	pub(super) handshake_done: bool,
	/// For each enqueued NEW_TOKEN frame, a copy of the path's remote address
	///
	/// There are 2 reasons this is unusual:
	///
	/// - If the path changes, NEW_TOKEN frames bound for the old path are not retransmitted on the
	///   new path. That is why this field stores the remote address: so that ones for old paths
	///   can be filtered out.
	/// - If a token is lost, a new randomly generated token is re-transmitted, rather than the
	///   original. This is so that if both transmissions are received, the client won't risk
	///   sending the same token twice. That is why this field does _not_ store any actual token.
	///
	/// It is true that a QUIC endpoint will only want to effectively have NEW_TOKEN frames
	/// enqueued for its current path at a given point in time. Based on that, we could conceivably
	/// change this from a vector to an `Option<(SocketAddr, usize)>` or just a `usize` or
	/// something. However, due to the transport architecture, it is considerably simpler to not do
	/// that; consider what such a change would mean for implementing `BitOrAssign` on Self.
	pub(super) new_tokens: Vec<SocketAddr>,
}

impl Retransmits {
	/// Nothing to send
	pub(super) const fn new() -> Self {
		Self {
			max_data: false,
			data_blocked: false,
			max_stream_id: [false; 2],
			streams_blocked: [false; 2],
			reset_stream: BTreeMap::new(),
			stop_sending: Vec::new(),
			max_stream_data: BTreeSet::new(),
			stream_data_blocked: BTreeSet::new(),
			crypto: VecDeque::new(),
			new_cids: Vec::new(),
			retire_cids: Vec::new(),
			ack_frequency: false,
			handshake_done: false,
			new_tokens: Vec::new(),
		}
	}

	/// Queue the retirement of the peer's `cids` on `path`, for a connection that keeps up to
	/// `paths` paths, each with the peer's connection IDs
	pub(super) fn retire_cids(&mut self, path: PathId, cids: Range<u64>, paths: u64) -> Result<(), TransportError> {
		// We don't bother counting in-flight frames because those are bounded by congestion control.
		// Callers pass at most `CidQueue::LEN` sequences, each checked against a queue the cap keeps
		// short.
		let new = cids
			.clone()
			.filter(|&seq| !self.retire_cids.contains(&(path, seq)))
			.count();
		let max = Self::MAX_PENDING_RETIRED_CIDS.saturating_mul(paths);
		if (self.retire_cids.len() as u64).saturating_add(new as u64) > max {
			return Err(TransportError::CONNECTION_ID_LIMIT_ERROR(
				"queued too many retired CIDs",
			));
		}

		for seq in cids {
			self.retire_cid(path, seq);
		}
		Ok(())
	}

	/// Queue the retirement of the peer's `sequence` on `path`, unless it already is
	fn retire_cid(&mut self, path: PathId, sequence: u64) {
		if !self.retire_cids.contains(&(path, sequence)) {
			self.retire_cids.push((path, sequence));
		}
	}

	/// How many more retirements the cap leaves room for, for a connection that keeps up to
	/// `paths` paths
	pub(super) fn retire_room(&self, paths: u64) -> u64 {
		Self::MAX_PENDING_RETIRED_CIDS
			.saturating_mul(paths)
			.saturating_sub(self.retire_cids.len() as u64)
	}

	/// Drop what is queued only for `path`, which is gone
	pub(super) fn forget_path(&mut self, path: PathId) {
		self.new_cids.retain(|cid| cid.path != path);
		self.retire_cids.retain(|&(p, _)| p != path);
	}

	/// Whether nothing is left to send, for a queue or a record whose stream IDs are all sendable
	pub(super) fn is_empty(&self, streams: &StreamsState) -> bool {
		#[cfg(debug_assertions)]
		self.assert_sendable(streams);
		!self.max_data
			&& !(self.data_blocked && streams.can_send_data_blocked())
			&& !self.max_stream_id.into_iter().any(|x| x)
			&& !self.streams_blocked.into_iter().any(|x| x)
			&& self.reset_stream.is_empty()
			&& self.stop_sending.is_empty()
			&& self.max_stream_data.is_empty()
			&& self.stream_data_blocked.is_empty()
			&& self.crypto.is_empty()
			&& self.new_cids.is_empty()
			&& self.retire_cids.is_empty()
			&& !self.ack_frequency
			&& !self.handshake_done
			&& self.new_tokens.is_empty()
	}

	/// Whether an empty queue still holds capacity, or a DATA_BLOCKED now obsolete
	///
	/// The queues of stream IDs do not count: they free all but one node as they empty, and that
	/// node too unless the packet that wrote the last ID left another frame queued.
	fn retains_capacity(&self) -> bool {
		self.data_blocked
			|| self.stop_sending.capacity() != 0
			|| self.crypto.capacity() != 0
			|| self.new_cids.capacity() != 0
			|| self.retire_cids.capacity() != 0
			|| self.new_tokens.capacity() != 0
	}

	/// Drop `id`'s RESET_STREAM, now that the stream is freed
	pub(super) fn drop_reset(&mut self, id: StreamId) {
		if self.reset_stream.remove(&id).is_some() && self.reset_stream.is_empty() {
			self.reset_stream = BTreeMap::new();
		}
	}

	/// Drop `id`'s MAX_STREAM_DATA, now that its final size is known or nobody reads it
	pub(super) fn drop_max_stream_data(&mut self, id: StreamId) {
		if self.max_stream_data.remove(&id) && self.max_stream_data.is_empty() {
			self.max_stream_data = BTreeSet::new();
		}
	}

	/// Drop `id`'s STREAM_DATA_BLOCKED, now that it writes nothing more or has new credit
	pub(super) fn drop_stream_data_blocked(&mut self, id: StreamId) {
		if self.stream_data_blocked.remove(&id) && self.stream_data_blocked.is_empty() {
			self.stream_data_blocked = BTreeSet::new();
		}
	}

	/// Panics if a queued stream ID's frame is obsolete
	#[cfg(debug_assertions)]
	fn assert_sendable(&self, streams: &StreamsState) {
		for &id in self.reset_stream.keys() {
			assert!(streams.can_send_reset(id), "obsolete RESET_STREAM queued for {id}");
		}
		for frame in &self.stop_sending {
			let id = frame.id;
			assert!(streams.owes_stop_sending(id), "obsolete STOP_SENDING queued for {id}");
		}
		for &id in &self.max_stream_data {
			assert!(
				streams.can_send_flow_control(id),
				"obsolete MAX_STREAM_DATA queued for {id}"
			);
		}
		for &id in &self.stream_data_blocked {
			assert!(
				streams.stream_data_blocked_limit(id).is_some(),
				"obsolete STREAM_DATA_BLOCKED queued for {id}"
			);
		}
	}

	/// Queue again what `sent` recorded that is not obsolete since, returning whether anything was
	pub(super) fn requeue(&mut self, sent: ThinRetransmits, streams: &StreamsState) -> bool {
		let Some(mut sent) = sent.retransmits else {
			return false;
		};
		sent.reset_stream.retain(|&id, _| streams.can_send_reset(id));
		sent.stop_sending.retain(|frame| streams.owes_stop_sending(frame.id));
		sent.max_stream_data.retain(|&id| streams.can_send_flow_control(id));
		sent.stream_data_blocked
			.retain(|&id| streams.stream_data_blocked_limit(id).is_some());
		if sent.is_empty(streams) {
			return false;
		}
		self.merge(*sent);
		true
	}

	/// Queue all of `sent`, whose stream IDs are all sendable
	pub(super) fn merge(&mut self, sent: Self) {
		// We reduce in-stream head-of-line blocking by queueing retransmits before other data for
		// STREAM frames.
		self.max_data |= sent.max_data;
		self.data_blocked |= sent.data_blocked;
		for dir in Dir::iter() {
			self.max_stream_id[dir as usize] |= sent.max_stream_id[dir as usize];
			self.streams_blocked[dir as usize] |= sent.streams_blocked[dir as usize];
		}
		for (id, reliable_size) in sent.reset_stream {
			// One queued since has the newer Reliable Size
			self.reset_stream.entry(id).or_insert(reliable_size);
		}
		self.stop_sending.extend_from_slice(&sent.stop_sending);
		self.max_stream_data.extend(sent.max_stream_data);
		self.stream_data_blocked.extend(sent.stream_data_blocked);
		queue_crypto(&mut self.crypto, sent.crypto);
		self.new_cids.extend(&sent.new_cids);
		// A lost packet's, still queued again by a stale NEW_CONNECTION_ID, is queued once
		for (path, sequence) in sent.retire_cids {
			self.retire_cid(path, sequence);
		}
		self.ack_frequency |= sent.ack_frequency;
		self.handshake_done |= sent.handshake_done;
		self.new_tokens.extend_from_slice(&sent.new_tokens);
	}

	/// Ensure `pending_retired` cannot grow without bound, per path the connection may keep: the
	/// peer may retire the connection IDs of every path ID at once
	///
	/// Limit is somewhat arbitrary but very permissive.
	const MAX_PENDING_RETIRED_CIDS: u64 = CidQueue::LEN as u64 * 10;
}

/// RFC 10069's frames due, each at most once, or those a packet carried
///
/// Only the many-path route sends them, so it keeps them apart from [`Retransmits`], which every
/// route's packets carry.
#[derive(Debug, Default, Clone)]
pub(crate) struct PathFrames {
	/// Each path to send PATH_ABANDON for, with its error code
	pub(super) abandon: Vec<(PathId, VarInt)>,
	/// Whether a MAX_PATH_ID with the current limit is due
	pub(super) max_path_id: bool,
	/// Whether a PATHS_BLOCKED with the peer's current limit is due
	pub(super) paths_blocked: bool,
	/// Each path to send PATH_CIDS_BLOCKED for
	pub(super) cids_blocked: Vec<PathId>,
	/// Each path to send this end's PATH_STATUS_AVAILABLE or PATH_STATUS_BACKUP for, with the
	/// frame's sequence number: due, the path's latest, or carried, the one a packet sent
	pub(super) status: Vec<(PathId, u64)>,
}

impl PathFrames {
	/// Queue `path`'s PATH_ABANDON, once
	pub(super) fn abandon(&mut self, path: PathId, code: VarInt) {
		if !self.abandon.iter().any(|&(p, _)| p == path) {
			self.abandon.push((path, code));
		}
	}

	/// Queue `path`'s PATH_CIDS_BLOCKED, once
	pub(super) fn cids_blocked(&mut self, path: PathId) {
		if !self.cids_blocked.contains(&path) {
			self.cids_blocked.push(path);
		}
	}

	/// Drop `path`'s PATH_CIDS_BLOCKED, now that it has a connection ID of the peer's
	pub(super) fn cids_unblocked(&mut self, path: PathId) {
		self.cids_blocked.retain(|&p| p != path);
	}

	/// Queue `path`'s PATH_STATUS with sequence number `sequence`, in place of any older one
	pub(super) fn status(&mut self, path: PathId, sequence: u64) {
		match self.status.iter_mut().find(|(p, _)| *p == path) {
			Some(queued) => queued.1 = queued.1.max(sequence),
			None => self.status.push((path, sequence)),
		}
	}

	pub(super) fn is_empty(&self) -> bool {
		self.abandon.is_empty()
			&& !self.max_path_id
			&& !self.paths_blocked
			&& self.cids_blocked.is_empty()
			&& self.status.is_empty()
	}

	/// Drop what is queued only for `path`, which is gone, but its PATH_ABANDON
	pub(super) fn forget_path(&mut self, path: PathId) {
		self.cids_blocked.retain(|&p| p != path);
		self.status.retain(|&(p, _)| p != path);
	}
}

/// Queue CRYPTO frames in offset order, so the lowest the peer may be missing goes first
///
/// A peer buffers only so far past the offset it is missing, so a retransmission sent behind
/// later offsets can exceed its CRYPTO buffer and close the handshake.
pub(super) fn queue_crypto(queue: &mut VecDeque<frame::Crypto>, frames: impl IntoIterator<Item = frame::Crypto>) {
	for frame in frames {
		let at = queue.partition_point(|queued| queued.offset <= frame.offset);
		queue.insert(at, frame);
	}
}

/// A variant of `Retransmits` which only allocates storage when required
#[derive(Debug, Default, Clone)]
pub(super) struct ThinRetransmits {
	retransmits: Option<Box<Retransmits>>,
}

impl ThinRetransmits {
	/// Returns `true` if no retransmits are necessary
	pub(super) fn is_empty(&self, streams: &StreamsState) -> bool {
		match &self.retransmits {
			Some(retransmits) => retransmits.is_empty(streams),
			None => true,
		}
	}

	/// Returns a reference to the retransmits stored in this box
	pub(super) fn get(&self) -> Option<&Retransmits> {
		self.retransmits.as_deref()
	}

	/// Returns a mutable reference to the stored retransmits
	///
	/// This function will allocate a backing storage if required.
	pub(super) fn get_or_create(&mut self) -> &mut Retransmits {
		if self.retransmits.is_none() {
			self.retransmits = Some(Box::default());
		}
		self.retransmits.as_deref_mut().unwrap()
	}
}

/// RFC4303-style sliding window packet number deduplicator.
///
/// A contiguous bitfield, where each bit corresponds to a packet number and the rightmost bit is
/// always set. A set bit represents a packet that has been successfully authenticated. Bits left of
/// the window are assumed to be set.
///
/// ```text
/// ...xxxxxxxxx 1 0
///     ^        ^ ^
/// window highest next
/// ```
pub(super) struct Dedup {
	window: Window,
	/// Lowest packet number higher than all yet authenticated.
	next: u64,
}

impl Dedup {
	/// Construct an empty window positioned at the start.
	pub(super) fn new() -> Self {
		Self { window: 0, next: 0 }
	}

	/// Whether any packet authenticated here yet
	pub(super) fn any(&self) -> bool {
		self.next != 0
	}

	/// Highest packet number authenticated.
	fn highest(&self) -> u64 {
		self.next - 1
	}

	/// Record a newly authenticated packet number.
	///
	/// Returns whether the packet might be a duplicate.
	pub(super) fn insert(&mut self, packet: u64) -> bool {
		if let Some(diff) = packet.checked_sub(self.next) {
			// Right of window
			self.window = ((self.window << 1) | 1)
				.checked_shl(cmp::min(diff, u64::from(u32::MAX)) as u32)
				.unwrap_or(0);
			self.next = packet + 1;
			false
		} else if self.highest() - packet < WINDOW_SIZE {
			// Within window
			if let Some(bit) = (self.highest() - packet).checked_sub(1) {
				// < highest
				let mask = 1 << bit;
				let duplicate = self.window & mask != 0;
				self.window |= mask;
				duplicate
			} else {
				// == highest
				true
			}
		} else {
			// Left of window
			true
		}
	}

	/// Returns the packet number of the smallest packet missing between the provided interval
	///
	/// If there are no missing packets, returns `None`
	fn smallest_missing_in_interval(&self, lower_bound: u64, upper_bound: u64) -> Option<u64> {
		debug_assert!(lower_bound <= upper_bound);
		debug_assert!(upper_bound <= self.highest());
		const BITFIELD_SIZE: u64 = Window::BITS as u64;

		// Since we already know the packets at the boundaries have been received, we only need to
		// check those in between them (this removes the necessity of extra logic to deal with the
		// highest packet, which is stored outside the bitfield)
		let lower_bound = lower_bound + 1;
		let upper_bound = upper_bound.saturating_sub(1);

		// Note: the offsets are counted from the right
		// The highest packet is not included in the bitfield, so we subtract 1 to account for that
		let start_offset = (self.highest() - upper_bound).max(1) - 1;
		if start_offset >= BITFIELD_SIZE {
			// The start offset is outside of the window. All packets outside of the window are
			// considered to be received.
			return None;
		}

		let end_offset_exclusive = self.highest().saturating_sub(lower_bound);

		// The range is clamped at the edge of the window, because any earlier packets are
		// considered to be received
		let range_len = end_offset_exclusive.saturating_sub(start_offset).min(BITFIELD_SIZE);
		if range_len == 0 {
			return None;
		}

		// Ensure the shift is within bounds (we already know start_offset < BITFIELD_SIZE,
		// because of the early return)
		let mask = if range_len == BITFIELD_SIZE {
			u128::MAX
		} else {
			((1u128 << range_len) - 1) << start_offset
		};
		let gaps = !self.window & mask;

		let smallest_missing_offset = 128 - gaps.leading_zeros() as u64;
		let smallest_missing_packet = self.highest() - smallest_missing_offset;

		if smallest_missing_packet <= upper_bound {
			Some(smallest_missing_packet)
		} else {
			None
		}
	}

	/// Returns true if there are any missing packets between the provided interval
	///
	/// The provided packet numbers must have been received before calling this function
	fn missing_in_interval(&self, lower_bound: u64, upper_bound: u64) -> bool {
		self.smallest_missing_in_interval(lower_bound, upper_bound).is_some()
	}
}

/// Inner bitfield type
///
/// Because QUIC never reuses packet numbers, this only needs to be large enough to deal with
/// packets that are reordered but still delivered in a timely manner.
type Window = u128;

/// Number of packets tracked by `Dedup`
const WINDOW_SIZE: u64 = 1 + size_of::<Window>() as u64 * 8;

/// Indicates which data is available for sending
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct SendableFrames {
	pub(super) acks: bool,
	pub(super) other: bool,
}

impl SendableFrames {
	/// Returns that no data is available for sending
	pub(super) fn empty() -> Self {
		Self {
			acks: false,
			other: false,
		}
	}

	/// Whether no data is sendable
	pub(super) fn is_empty(&self) -> bool {
		!self.acks && !self.other
	}
}

#[derive(Debug)]
pub(super) struct PendingAcks {
	/// Whether we should send an ACK immediately, even if that means sending an ACK-only packet
	///
	/// When `immediate_ack_required` is false, the normal behavior is to send ACK frames only when
	/// there is other data to send, or when the `MaxAckDelay` timer expires.
	immediate_ack_required: bool,
	/// The number of ack-eliciting packets received since the last ACK frame was sent
	///
	/// Once the count _exceeds_ `ack_eliciting_threshold`, an immediate ACK is required
	ack_eliciting_since_last_ack_sent: u64,
	non_ack_eliciting_since_last_ack_sent: u64,
	ack_eliciting_threshold: u64,
	/// The reordering threshold, controlling how we respond to out-of-order ack-eliciting packets
	///
	/// Different values enable different behavior:
	///
	/// * `0`: no special action is taken
	/// * `1`: an ACK is immediately sent if it is out-of-order according to RFC 9000
	/// * `>1`: an ACK is immediately sent if it is out-of-order according to the ACK frequency draft
	reordering_threshold: u64,
	/// The earliest ack-eliciting packet since the last ACK was sent, used to calculate the moment
	/// upon which `max_ack_delay` elapses
	earliest_ack_eliciting_since_last_ack_sent: Option<Instant>,
	/// The packet number ranges of ack-eliciting packets the peer hasn't confirmed receipt of ACKs
	/// for
	ranges: ArrayRangeSet,
	/// The packet with the largest packet number, and the time upon which it was received (used to
	/// calculate ACK delay in [`PendingAcks::ack_delay`])
	largest_packet: Option<(u64, Instant)>,
	/// The ack-eliciting packet we have received with the largest packet number
	largest_ack_eliciting_packet: Option<u64>,
	/// The largest acknowledged packet number sent in an ACK frame
	largest_acked: Option<u64>,
}

impl PendingAcks {
	fn new() -> Self {
		Self {
			immediate_ack_required: false,
			ack_eliciting_since_last_ack_sent: 0,
			non_ack_eliciting_since_last_ack_sent: 0,
			ack_eliciting_threshold: 1,
			reordering_threshold: 1,
			earliest_ack_eliciting_since_last_ack_sent: None,
			ranges: ArrayRangeSet::default(),
			largest_packet: None,
			largest_ack_eliciting_packet: None,
			largest_acked: None,
		}
	}

	pub(super) fn set_ack_frequency_params(&mut self, frame: &frame::AckFrequency) {
		self.ack_eliciting_threshold = frame.ack_eliciting_threshold.into_inner();
		self.reordering_threshold = frame.reordering_threshold.into_inner();
	}

	/// The ACK-eliciting and reordering thresholds it acknowledges by
	#[cfg(test)]
	pub(super) fn thresholds(&self) -> (u64, u64) {
		(self.ack_eliciting_threshold, self.reordering_threshold)
	}

	/// Take `other`'s ACK_FREQUENCY thresholds, which the peer set for every path
	pub(super) fn follow(&mut self, other: &Self) {
		self.ack_eliciting_threshold = other.ack_eliciting_threshold;
		self.reordering_threshold = other.reordering_threshold;
	}

	pub(super) fn set_immediate_ack_required(&mut self) {
		self.immediate_ack_required = true;
	}

	pub(super) fn on_max_ack_delay_timeout(&mut self) {
		self.immediate_ack_required = self.ack_eliciting_since_last_ack_sent > 0;
	}

	pub(super) fn max_ack_delay_timeout(&self, max_ack_delay: Duration) -> Option<Instant> {
		self.earliest_ack_eliciting_since_last_ack_sent
			.map(|earliest_unacked| earliest_unacked.saturating_add(max_ack_delay))
	}

	/// Whether an ACK-eliciting packet has waited at least `delay` for its acknowledgement
	pub(super) fn held_since(&self, now: Instant, delay: Duration) -> bool {
		self.earliest_ack_eliciting_since_last_ack_sent
			.is_some_and(|earliest| earliest.saturating_add(delay) <= now)
	}

	/// Whether any ACK frames can be sent even if doing so requires a dedicated packet
	pub(super) fn can_send(&self) -> bool {
		self.immediate_ack_required && !self.ranges.is_empty()
	}

	/// Whether an ack-eliciting packet arrived since the last ACK frame went out
	pub(super) fn heard_since_sent(&self) -> bool {
		self.ack_eliciting_since_last_ack_sent > 0
	}

	/// Whether any ACK frames can be sent in data-initiated packets
	pub(super) fn can_send_with_other_frames(&self) -> bool {
		!self.ranges.is_empty()
	}

	/// Returns the delay since the packet with the largest packet number was received
	pub(super) fn ack_delay(&self, now: Instant) -> Duration {
		self.largest_packet.map_or_else(Duration::default, |(_, received)| {
			now.saturating_duration_since(received)
		})
	}

	/// Handle receipt of a new packet
	///
	/// Returns true if the max ack delay timer should be armed
	// Forced inline for `wire_decode[frames_1/packets_64]`: a per-packet leaf the one-path
	// route inlined as its only caller, which the many-path route's second call moves out of line
	#[inline(always)]
	pub(super) fn packet_received(
		&mut self,
		now: Instant,
		packet_number: u64,
		ack_eliciting: bool,
		dedup: &Dedup,
	) -> bool {
		if !ack_eliciting {
			self.non_ack_eliciting_since_last_ack_sent += 1;
			return false;
		}

		let prev_largest_ack_eliciting = self.largest_ack_eliciting_packet.unwrap_or(0);

		// Track largest ack-eliciting packet
		self.largest_ack_eliciting_packet = self
			.largest_ack_eliciting_packet
			.map(|pn| pn.max(packet_number))
			.or(Some(packet_number));

		// Handle ack_eliciting_threshold
		self.ack_eliciting_since_last_ack_sent += 1;
		self.immediate_ack_required |= self.ack_eliciting_since_last_ack_sent > self.ack_eliciting_threshold;

		// Handle out-of-order packets
		self.immediate_ack_required |= self.is_out_of_order(packet_number, prev_largest_ack_eliciting, dedup);

		// Arm max_ack_delay timer if necessary
		if self.earliest_ack_eliciting_since_last_ack_sent.is_none() && !self.can_send() {
			self.earliest_ack_eliciting_since_last_ack_sent = Some(now);
			return true;
		}

		false
	}

	// Forced inline for `wire_decode[frames_1/packets_64]`: a per-packet leaf the one-path
	// route inlined as its only caller, which the many-path route's second call moves out of line
	#[inline(always)]
	fn is_out_of_order(&self, packet_number: u64, prev_largest_ack_eliciting: u64, dedup: &Dedup) -> bool {
		match self.reordering_threshold {
			0 => false,
			1 => {
				// From https://www.rfc-editor.org/rfc/rfc9000#section-13.2.1-7
				packet_number < prev_largest_ack_eliciting
					|| dedup.missing_in_interval(prev_largest_ack_eliciting, packet_number)
			}
			_ => {
				// From draft-ietf-quic-ack-frequency-14 section 6.2: send an ACK immediately if
				// doing so would cause the sender to detect a new packet loss
				let Some((largest_acked, largest_unacked)) = self.largest_acked.zip(self.largest_ack_eliciting_packet)
				else {
					return false;
				};
				// The largest packet number that could be declared lost without a new ACK being
				// sent. The search excludes its lower bound, so the missing packet just above it
				// counts. With fewer reported than the threshold, none could be, so every gap past
				// the space's first packet counts.
				let largest_reported_missing = largest_acked.saturating_sub(self.reordering_threshold);
				let Some(smallest_missing_unreported) =
					dedup.smallest_missing_in_interval(largest_reported_missing, largest_unacked)
				else {
					return false;
				};
				largest_unacked - smallest_missing_unreported >= self.reordering_threshold
			}
		}
	}

	/// Should be called whenever ACKs have been sent
	///
	/// This will suppress sending further ACKs until additional ACK eliciting frames arrive
	pub(super) fn acks_sent(&mut self) {
		// It is possible (though unlikely) that the ACKs we just sent do not cover all the
		// ACK-eliciting packets we have received (e.g. if there is not enough room in the packet to
		// fit all the ranges). To keep things simple, however, we assume they do. If there are
		// indeed some ACKs that weren't covered, the packets might be ACKed later anyway, because
		// they are still contained in `self.ranges`. If we somehow fail to send the ACKs at a later
		// moment, the peer will assume the packets got lost and will retransmit their frames in a
		// new packet, which is suboptimal, because we already received them. Our assumption here is
		// that simplicity results in code that is more performant, even in the presence of
		// occasional redundant retransmits.
		self.immediate_ack_required = false;
		self.ack_eliciting_since_last_ack_sent = 0;
		self.non_ack_eliciting_since_last_ack_sent = 0;
		self.earliest_ack_eliciting_since_last_ack_sent = None;
		self.largest_acked = self.largest_ack_eliciting_packet;
	}

	/// Hold `count` packets numbered far enough apart that each gap takes an eight-byte varint, as
	/// a peer skipping packet numbers leaves them, ACK-eliciting and `due` now or only heard
	#[cfg(test)]
	pub(super) fn spread(&mut self, count: u64, due: bool, now: Instant) {
		for i in 0..count {
			self.insert_one(i << 31, now);
		}
		self.ack_eliciting_since_last_ack_sent = 1;
		self.immediate_ack_required = due;
	}

	/// Hold one range, due, whose largest packet number, length, and delay since `received` each
	/// take an eight-byte varint
	#[cfg(test)]
	pub(super) fn widest(&mut self, received: Instant) {
		let end = (1 << 40) + (1 << 31);
		self.ranges = ArrayRangeSet::new();
		self.ranges.insert((1 << 40)..end);
		self.largest_packet = Some((end - 1, received));
		self.ack_eliciting_since_last_ack_sent = 1;
		self.immediate_ack_required = true;
	}

	/// Insert one packet that needs to be acknowledged
	pub(super) fn insert_one(&mut self, packet: u64, now: Instant) {
		self.ranges.insert_one(packet);

		if self.largest_packet.is_none_or(|(pn, _)| packet > pn) {
			self.largest_packet = Some((packet, now));
		}

		if self.ranges.len() > MAX_ACK_BLOCKS {
			self.ranges.pop_min();
		}
	}

	/// Remove ACKs of packets numbered at or below `max` from the set of pending ACKs
	pub(super) fn subtract_below(&mut self, max: u64) {
		self.ranges.remove(0..(max + 1));
	}

	/// Returns the set of currently pending ACK ranges
	pub(super) fn ranges(&self) -> &ArrayRangeSet {
		&self.ranges
	}

	/// Whether to bundle an ACK for timely loss detection even if the peer sends only ACKs.
	pub(super) fn maybe_ack_non_eliciting(&self) -> bool {
		const LAZY_ACK_THRESHOLD: u64 = 10;
		self.non_ack_eliciting_since_last_ack_sent > LAZY_ACK_THRESHOLD
	}
}

/// Helper for mitigating [optimistic ACK attacks]
///
/// A malicious peer could prompt the local application to begin a large data transfer, and then
/// send ACKs without first waiting for data to be received. This could defeat congestion control,
/// allowing the connection to consume disproportionate resources. We therefore occasionally skip
/// packet numbers, and classify any ACK referencing a skipped packet number as a transport error.
///
/// Skipped packet numbers occur only in the application data space (where costly transfers might
/// take place) and are distributed exponentially to reflect the reduced likelihood and impact of
/// bad behavior from a peer that has been well-behaved for an extended period.
///
/// ACKs for packet numbers that have not yet been allocated are also a transport error, but an
/// attacker with knowledge of the congestion control algorithm in use could time falsified ACKs to
/// arrive after the packets they reference are sent.
///
/// [optimistic ACK attacks]: https://www.rfc-editor.org/rfc/rfc9000.html#name-optimistic-ack-attack
pub(super) struct PacketNumberFilter {
	/// Next outgoing packet number to skip
	next_skipped_packet_number: u64,
	/// Most recently skipped packet number
	prev_skipped_packet_number: Option<u64>,
	/// Next packet number to skip is randomly selected from 2^n..2^n+1
	exponent: u32,
}

impl PacketNumberFilter {
	pub(super) fn new(rng: &mut (impl Rng + ?Sized)) -> Self {
		// First skipped PN is in 0..64
		let exponent = 6;
		Self {
			next_skipped_packet_number: rng.random_range(0..2u64.saturating_pow(exponent)),
			prev_skipped_packet_number: None,
			exponent,
		}
	}

	#[cfg(test)]
	pub(super) fn disabled() -> Self {
		Self {
			next_skipped_packet_number: u64::MAX,
			prev_skipped_packet_number: None,
			exponent: u32::MAX,
		}
	}

	pub(super) fn peek(&self, space: &NumberSpace) -> u64 {
		let n = space.next_packet_number;
		if n != self.next_skipped_packet_number {
			return n;
		}
		n + 1
	}

	// Forced inline for `receive_lease_counted[read/streams_1/packets_2]`: a per-packet leaf the one-path
	// route inlined as its only caller, which the many-path route's second call moves out of line
	#[inline(always)]
	pub(super) fn allocate(&mut self, rng: &mut (impl Rng + ?Sized), space: &mut NumberSpace) -> u64 {
		let n = space.get_tx_number();
		if n != self.next_skipped_packet_number {
			return n;
		}

		trace!("skipping pn {n}");
		// Skip this packet number, and choose the next one to skip
		self.prev_skipped_packet_number = Some(self.next_skipped_packet_number);
		let next_exponent = self.exponent.saturating_add(1);
		self.next_skipped_packet_number =
			rng.random_range(2u64.saturating_pow(self.exponent)..2u64.saturating_pow(next_exponent));
		self.exponent = next_exponent;

		space.get_tx_number()
	}

	pub(super) fn check_ack(
		&self,
		space_id: SpaceId,
		range: std::ops::RangeInclusive<u64>,
	) -> Result<(), TransportError> {
		if space_id == SpaceId::Data && self.prev_skipped_packet_number.is_some_and(|x| range.contains(&x)) {
			return Err(TransportError::PROTOCOL_VIOLATION("unsent packet acked"));
		}
		Ok(())
	}
}

/// Ensures we can always fit all our ACKs in a single minimum-MTU packet with room to spare
const MAX_ACK_BLOCKS: usize = 64;

#[cfg(test)]
mod test {
	use super::*;

	/// An ACK of many ranges newly acknowledges the tracked packets they cover, each once
	#[test]
	fn newly_acked_covers_every_range() {
		let now = Instant::ZERO;
		let mut space = NumberSpace::new(now);
		for pn in 0..100 {
			space.sent_packets.insert(
				pn,
				SentPacket {
					path_generation: 0,
					time_sent: now,
					size: 1200,
					ack_eliciting: true,
					congestion: None,
					largest_acked: None,
					retransmits: Default::default(),
					stream_frames: Default::default(),
					bandwidth_probe: false,
					ecn: false,
				},
			);
		}
		// Already acknowledged
		space.sent_packets.remove(40);
		let mut ranges = ArrayRangeSet::new();
		for start in (0..100).step_by(5) {
			ranges.insert(start..start + 3);
		}
		let mut buf = Vec::new();
		frame::Ack::encode(0, &ranges, None, false, &mut buf);
		let Some(Ok(frame::Frame::Ack(ack))) = frame::Iter::new(buf.into(), false).unwrap().next() else {
			panic!("expected an ACK");
		};
		let filter = PacketNumberFilter::disabled();
		let mut newly_acked = ArrayRangeSet::new();
		space
			.newly_acked(&filter, SpaceId::Data, &ack, &mut newly_acked)
			.unwrap();
		let expected: Vec<_> = (0..100).filter(|pn| pn % 5 < 3 && *pn != 40).collect();
		assert_eq!(newly_acked.elts().collect::<Vec<_>>(), expected);
	}

	#[test]
	fn sanity() {
		let mut dedup = Dedup::new();
		assert!(!dedup.insert(0));
		assert_eq!(dedup.next, 1);
		assert_eq!(dedup.window, 0b1);
		assert!(dedup.insert(0));
		assert_eq!(dedup.next, 1);
		assert_eq!(dedup.window, 0b1);
		assert!(!dedup.insert(1));
		assert_eq!(dedup.next, 2);
		assert_eq!(dedup.window, 0b11);
		assert!(!dedup.insert(2));
		assert_eq!(dedup.next, 3);
		assert_eq!(dedup.window, 0b111);
		assert!(!dedup.insert(4));
		assert_eq!(dedup.next, 5);
		assert_eq!(dedup.window, 0b11110);
		assert!(!dedup.insert(7));
		assert_eq!(dedup.next, 8);
		assert_eq!(dedup.window, 0b1111_0100);
		assert!(dedup.insert(4));
		assert!(!dedup.insert(3));
		assert_eq!(dedup.next, 8);
		assert_eq!(dedup.window, 0b1111_1100);
		assert!(!dedup.insert(6));
		assert_eq!(dedup.next, 8);
		assert_eq!(dedup.window, 0b1111_1101);
		assert!(!dedup.insert(5));
		assert_eq!(dedup.next, 8);
		assert_eq!(dedup.window, 0b1111_1111);
	}

	#[test]
	fn happypath() {
		let mut dedup = Dedup::new();
		for i in 0..(2 * WINDOW_SIZE) {
			assert!(!dedup.insert(i));
			for j in 0..=i {
				assert!(dedup.insert(j));
			}
		}
	}

	#[test]
	fn jump() {
		let mut dedup = Dedup::new();
		dedup.insert(2 * WINDOW_SIZE);
		assert!(dedup.insert(WINDOW_SIZE));
		assert_eq!(dedup.next, 2 * WINDOW_SIZE + 1);
		assert_eq!(dedup.window, 0);
		assert!(!dedup.insert(WINDOW_SIZE + 1));
		assert_eq!(dedup.next, 2 * WINDOW_SIZE + 1);
		assert_eq!(dedup.window, 1 << (WINDOW_SIZE - 2));
	}

	#[test]
	fn dedup_has_missing() {
		let mut dedup = Dedup::new();

		dedup.insert(0);
		assert!(!dedup.missing_in_interval(0, 0));

		dedup.insert(1);
		assert!(!dedup.missing_in_interval(0, 1));

		dedup.insert(3);
		assert!(dedup.missing_in_interval(1, 3));

		dedup.insert(4);
		assert!(!dedup.missing_in_interval(3, 4));
		assert!(dedup.missing_in_interval(0, 4));

		dedup.insert(2);
		assert!(!dedup.missing_in_interval(0, 4));
	}

	#[test]
	fn dedup_outside_of_window_has_missing() {
		let mut dedup = Dedup::new();

		for i in 0..140 {
			dedup.insert(i);
		}

		// 0 and 4 are outside of the window
		assert!(!dedup.missing_in_interval(0, 4));
		dedup.insert(160);
		assert!(!dedup.missing_in_interval(0, 4));
		assert!(!dedup.missing_in_interval(0, 140));
		assert!(dedup.missing_in_interval(0, 160));
	}

	#[test]
	fn dedup_smallest_missing() {
		let mut dedup = Dedup::new();

		dedup.insert(0);
		assert_eq!(dedup.smallest_missing_in_interval(0, 0), None);

		dedup.insert(1);
		assert_eq!(dedup.smallest_missing_in_interval(0, 1), None);

		dedup.insert(5);
		dedup.insert(7);
		assert_eq!(dedup.smallest_missing_in_interval(0, 7), Some(2));
		assert_eq!(dedup.smallest_missing_in_interval(5, 7), Some(6));

		dedup.insert(2);
		assert_eq!(dedup.smallest_missing_in_interval(1, 7), Some(3));

		dedup.insert(170);
		dedup.insert(172);
		dedup.insert(300);
		assert_eq!(dedup.smallest_missing_in_interval(170, 172), None);

		dedup.insert(500);
		assert_eq!(dedup.smallest_missing_in_interval(0, 500), Some(372));
		assert_eq!(dedup.smallest_missing_in_interval(0, 373), Some(372));
		assert_eq!(dedup.smallest_missing_in_interval(0, 372), None);
	}

	#[test]
	fn pending_acks_first_packet_is_not_considered_reordered() {
		let mut acks = PendingAcks::new();
		let mut dedup = Dedup::new();
		dedup.insert(0);
		acks.packet_received(Instant::now(), 0, true, &dedup);
		assert!(!acks.immediate_ack_required);
	}

	#[test]
	fn pending_acks_after_immediate_ack_set() {
		let mut acks = PendingAcks::new();
		let mut dedup = Dedup::new();

		// Receive ack-eliciting packet
		dedup.insert(0);
		let now = Instant::now();
		acks.insert_one(0, now);
		acks.packet_received(now, 0, true, &dedup);

		// Sanity check
		assert!(!acks.ranges.is_empty());
		assert!(!acks.can_send());

		// Can send ACK after max_ack_delay exceeded
		acks.set_immediate_ack_required();
		assert!(acks.can_send());
	}

	#[test]
	fn pending_acks_ack_delay() {
		let mut acks = PendingAcks::new();
		let mut dedup = Dedup::new();

		let t1 = Instant::now();
		let t2 = t1.saturating_add(Duration::from_millis(2));
		let t3 = t2.saturating_add(Duration::from_millis(5));
		assert_eq!(acks.ack_delay(t1), Duration::from_millis(0));
		assert_eq!(acks.ack_delay(t2), Duration::from_millis(0));
		assert_eq!(acks.ack_delay(t3), Duration::from_millis(0));

		// In-order packet
		dedup.insert(0);
		acks.insert_one(0, t1);
		acks.packet_received(t1, 0, true, &dedup);
		assert_eq!(acks.ack_delay(t1), Duration::from_millis(0));
		assert_eq!(acks.ack_delay(t2), Duration::from_millis(2));
		assert_eq!(acks.ack_delay(t3), Duration::from_millis(7));

		// Out of order (higher than expected)
		dedup.insert(3);
		acks.insert_one(3, t2);
		acks.packet_received(t2, 3, true, &dedup);
		assert_eq!(acks.ack_delay(t2), Duration::from_millis(0));
		assert_eq!(acks.ack_delay(t3), Duration::from_millis(5));

		// Out of order (lower than expected, so previous instant is kept)
		dedup.insert(2);
		acks.insert_one(2, t3);
		acks.packet_received(t3, 2, true, &dedup);
		assert_eq!(acks.ack_delay(t3), Duration::from_millis(5));
	}

	/// Which of the `received` packets elicit an immediate ACK under a Reordering Threshold of
	/// `threshold`, when only reordering elicits one, after an ACK of packets `0..acked`
	fn reordering_acks(threshold: u64, acked: u64, received: &[u64]) -> Vec<bool> {
		let now = Instant::now();
		let mut acks = PendingAcks::new();
		acks.set_ack_frequency_params(&frame::AckFrequency {
			sequence: crate::VarInt(0),
			ack_eliciting_threshold: crate::VarInt::MAX,
			request_max_ack_delay: crate::VarInt(25_000),
			reordering_threshold: crate::VarInt(threshold),
		});
		let mut dedup = Dedup::new();
		for pn in 0..acked {
			dedup.insert(pn);
			acks.insert_one(pn, now);
			acks.packet_received(now, pn, true, &dedup);
		}
		if acked > 0 {
			acks.acks_sent();
		}
		received
			.iter()
			.map(|&pn| {
				dedup.insert(pn);
				acks.insert_one(pn, now);
				acks.packet_received(now, pn, true, &dedup);
				let elicited = acks.can_send();
				if elicited {
					acks.acks_sent();
				}
				elicited
			})
			.collect()
	}

	/// draft-ietf-quic-ack-frequency-14 section 6.2.1's Tables 1 and 2, shifted past an earlier
	/// ACK of packets 0 to 10
	#[test]
	fn reordering_draft_tables_after_an_ack() {
		let shift = |pns: &[u64]| pns.iter().map(|pn| pn + 11).collect::<Vec<_>>();
		assert_eq!(
			reordering_acks(3, 11, &shift(&[0, 1, 3, 4, 5, 8, 9, 10])),
			[false, false, false, false, true, false, true, true]
		);
		assert_eq!(
			reordering_acks(5, 11, &shift(&[0, 1, 3, 5, 6, 7, 8, 9])),
			[false, false, false, false, false, true, false, true]
		);
	}

	fn counts(ect0: u64, ce: u64) -> Option<frame::EcnCounts> {
		Some(frame::EcnCounts { ect0, ect1: 0, ce })
	}

	/// Each forgotten packet excuses one count that no acknowledged packet explains, however the
	/// ACKs divide or order them
	#[test]
	fn forgotten_marks_are_charged_once() {
		let mut space = NumberSpace::new(Instant::ZERO);
		space.ecn_prior_forgotten = 20;
		// Acknowledged packets explain a rise whether or not their ACK arrived in order
		space.ecn_accounted = 5;
		space.on_forgotten_marks(counts(5, 0));
		space.ecn_accounted = 7;
		space.on_forgotten_marks(counts(5, 2));
		assert_eq!((space.ecn_prior_forgotten, space.ecn_prior_ce), (20, 0));

		for ce in (4..=22).step_by(2) {
			space.on_forgotten_marks(counts(5, ce));
			assert_eq!(space.ecn_prior_ce, ce);
		}
		assert_eq!(space.ecn_prior_forgotten, 0);
		assert_eq!(space.ecn_accounted, 27);
		space.on_forgotten_marks(counts(5, 22));
		assert_eq!(space.ecn_prior_forgotten, 0);
	}
}

#[cfg(kani)]
mod proofs;
