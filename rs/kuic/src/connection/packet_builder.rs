use bytes::Bytes;
use rand::RngExt;
use tracing::{trace, trace_span};

use super::{Conn, Route, SentFrames, paths::PathState, spaces::SentPacket};
use crate::{
	ConnectionId, Instant, TransportError, congestion,
	connection::ConnectionSide,
	frame::{self, Close, FrameStruct},
	packet::{FIXED_BIT, Header, InitialHeader, LongType, PacketNumber, PartialEncode, SpaceId},
};

/// A packet being written on path `P`, as its route names it
pub(super) struct PacketBuilder<P> {
	pub(super) datagram_start: usize,
	/// The path it goes out on
	pub(super) path: P,
	pub(super) space: SpaceId,
	pub(super) partial_encode: PartialEncode,
	pub(super) ack_eliciting: bool,
	pub(super) exact_number: u64,
	pub(super) short_header: bool,
	/// Smallest absolute position in the associated buffer that must be occupied by this packet's
	/// frames
	pub(super) min_size: usize,
	/// Largest absolute position in the associated buffer that may be occupied by this packet's
	/// frames
	pub(super) max_size: usize,
	pub(super) tag_len: usize,
	pub(super) _span: tracing::span::EnteredSpan,
}

/// Close the connection for `err`, found while building a packet
#[cold]
fn close_for<R: Route>(conn: &mut Conn<R>, now: Instant, err: TransportError) {
	conn.lose(err.clone().into());
	conn.close_inner(now, Close::Connection(err.into()));
}

/// Whether `space`'s keys may seal another packet within the AEAD's confidentiality limit (RFC 9001
/// section 6.6)
///
/// The last one they may seal is kept for the CONNECTION_CLOSE: a packet that would take it closes
/// the connection instead, and empties `buffer` so the caller can build the close there. Past the
/// limit nothing more can be sent, so the connection ends silently.
fn keys_can_seal<R: Route>(conn: &mut Conn<R>, now: Instant, space: SpaceId, buffer: &mut Vec<u8>) -> bool {
	let packets = &conn.spaces[space];
	let limit = packets.crypto.as_ref().unwrap().packet.local.confidentiality_limit();
	// A skipped packet number counts too, so the count can step over any one value
	let left = limit.saturating_sub(packets.sent_with_keys);
	if left > 1 || (left == 1 && conn.state.is_closed()) {
		return true;
	}
	let err = TransportError::AEAD_LIMIT_REACHED("confidentiality limit reached");
	if left == 1 {
		close_for(conn, now, err);
		buffer.clear();
	} else {
		conn.kill(err.into());
	}
	false
}

impl<P: Copy> PacketBuilder<P> {
	/// Write a new packet header to `buffer` and determine the packet's properties
	///
	/// Marks the connection drained and returns `None` if the confidentiality limit would be
	/// violated, the packet number cannot be encoded, or an Initial token leaves insufficient space
	/// for frames. Closes the connection and returns `None`, with `buffer` emptied, when only the
	/// CONNECTION_CLOSE still fits within the confidentiality limit. Closes the connection once too
	/// many packets go unacknowledged.
	#[expect(
		clippy::too_many_arguments,
		reason = "private plumbing; a single-use argument struct would only rename the parameters"
	)]
	pub(super) fn new<R: Route<Path = P>>(
		now: Instant,
		path: P,
		space_id: SpaceId,
		dst_cid: ConnectionId,
		buffer: &mut Vec<u8>,
		buffer_capacity: usize,
		datagram_start: usize,
		ack_eliciting: bool,
		conn: &mut Conn<R>,
	) -> Option<Self> {
		let version = conn.version.wire();
		// A 1-RTT key phase that is used up updates its keys. Only one that cannot yet goes on toward
		// the confidentiality limit, as the Initial and Handshake keys, which never update, always do.
		let spent = space_id != SpaceId::Data
			|| (conn.spaces.data.sent_with_keys >= conn.key_phase_size && !conn.force_key_update());
		if spent && !keys_can_seal(conn, now, space_id, buffer) {
			return None;
		}

		// Only a space with keys sends, which no discard has freed
		let packets = conn.spaces.get_mut(space_id)?;
		let p = &mut conn.paths[path];
		let numbers = &mut p.spaces[space_id];
		let next = numbers.next_packet_number;
		let exact_number = match space_id {
			SpaceId::Data => p.packet_number_filter.allocate(&mut conn.rng, numbers),
			_ => numbers.get_tx_number(),
		};
		// A skipped packet number counts toward the key phase as one sent does
		packets.sent_with_keys += numbers.next_packet_number - next;

		let span = trace_span!("send", space = ?space_id, pn = exact_number).entered();

		let largest_acked = numbers.largest_acked_packet.unwrap_or(0);
		let Some(number) = PacketNumber::new(exact_number, largest_acked) else {
			// The bound checked below closes the connection long before this, and a closed one
			// sends too little to cross the rest of the encodable range
			conn.kill(TransportError::PROTOCOL_VIOLATION("packet number too far past acknowledged").into());
			return None;
		};
		#[cfg(not(test))]
		let max_unacked_distance = crate::packet::MAX_UNACKED_DISTANCE;
		#[cfg(test)]
		let max_unacked_distance = conn.config.max_unacked_distance;
		let unacked_limit = exact_number - largest_acked >= max_unacked_distance;
		let header = match space_id {
			SpaceId::Data => Header::Short {
				dst_cid,
				number,
				spin: if conn.spin_enabled {
					conn.paths[path].spin
				} else {
					conn.rng.random()
				},
				key_phase: conn.key_phase,
			},
			SpaceId::Handshake => Header::Long {
				ty: LongType::Handshake,
				src_cid: conn.handshake_cid,
				dst_cid,
				number,
				version,
			},
			SpaceId::Initial => Header::Initial(InitialHeader {
				src_cid: conn.handshake_cid,
				dst_cid,
				token: match &conn.side {
					ConnectionSide::Client { token, .. } => token.clone(),
					ConnectionSide::Server { .. } => Bytes::new(),
				},
				number,
				version,
			}),
		};
		let partial_encode = header.encode(buffer, buffer_capacity.saturating_sub(buffer.len()));
		if conn.peer_params.grease_quic_bit && conn.rng.random() {
			buffer[partial_encode.start] ^= FIXED_BIT;
		}

		let crypto = packets.crypto.as_ref().unwrap();
		let (sample_size, tag_len) = (crypto.header.local.sample_size(), crypto.packet.local.tag_len());

		// Each packet must be large enough for header protection sampling, i.e. the combined
		// lengths of the encoded packet number and protected payload must be at least 4 bytes
		// longer than the sample required for header protection. Further, each packet should be at
		// least tag_len + 6 bytes larger than the destination CID on incoming packets so that the
		// peer may send stateless resets that are indistinguishable from regular traffic.

		// pn_len + payload_len + tag_len >= sample_size + 4
		// payload_len >= sample_size + 4 - pn_len - tag_len
		let min_size = Ord::max(
			buffer.len() + (sample_size + 4).saturating_sub(number.len() + tag_len),
			partial_encode.start + dst_cid.len() + 6,
		);
		let max_size = buffer_capacity.saturating_sub(tag_len);
		// A peer-provided Initial token can consume the space needed after the header.
		// Leave room for both a CONNECTION_CLOSE and a CRYPTO frame with data. The
		// CRYPTO writer uses a strict `< max_size` check, hence the extra byte;
		// CONNECTION_CLOSE can exactly fill the available space.
		let required_frame_space = Ord::max(frame::Crypto::SIZE_BOUND + 1, frame::ConnectionClose::SIZE_BOUND);
		if space_id == SpaceId::Initial
			&& (max_size < min_size || max_size.saturating_sub(buffer.len()) < required_frame_space)
		{
			buffer.truncate(partial_encode.start);
			// Both Retry and cached address validation tokens originate from the peer.
			conn.kill(TransportError::PROTOCOL_VIOLATION("Initial token leaves insufficient packet space").into());
			return None;
		}
		debug_assert!(max_size >= min_size);
		if unacked_limit && !conn.state.is_closed() {
			close_for(
				conn,
				now,
				TransportError::PROTOCOL_VIOLATION("too many unacknowledged packets"),
			);
		}

		Some(Self {
			datagram_start,
			path,
			space: space_id,
			partial_encode,
			exact_number,
			short_header: header.is_short(),
			min_size,
			max_size,
			tag_len,
			ack_eliciting,
			_span: span,
		})
	}

	/// Append the minimum amount of padding to the packet such that, after encryption, the
	/// enclosing datagram will occupy at least `min_size` bytes
	pub(super) fn pad_to(&mut self, min_size: u16) {
		// The datagram might already have a larger minimum size than the caller is requesting, if
		// e.g. we're coalescing packets and have populated more than `min_size` bytes with packets
		// already.
		// A size below the tag asks for no padding at all, rather than wrapping around
		self.min_size = Ord::max(
			self.min_size,
			self.datagram_start + usize::from(min_size).saturating_sub(self.tag_len),
		);
	}

	pub(super) fn finish_and_track<R: Route<Path = P>>(
		self,
		now: Instant,
		conn: &mut Conn<R>,
		sent: Option<SentFrames>,
		buffer: &mut Vec<u8>,
	) {
		let ack_eliciting = self.ack_eliciting;
		let exact_number = self.exact_number;
		let space_id = self.space;
		let path = self.path;
		let (size, padded) = self.finish(conn, now, buffer);
		let Some(sent) = sent else {
			return;
		};

		let size = match padded || ack_eliciting {
			true => size as u16,
			false => 0,
		};

		// Every packet counted in flight goes through the controller, which also paces it, and
		// spends the send rate cap.
		if let Some(cap) = conn.send_rate.as_mut().filter(|_| size != 0) {
			// Not every packet asked the cap first (a close or ACK-only one), so earn up to now
			// before charging, or time it sat full would be credited after the charge
			cap.refill(now);
			cap.charge(size.into());
		}
		let p = &mut conn.paths[path];
		let congestion = (size != 0).then(|| {
			let sent = congestion::Sent::new(now, size, p.data.in_flight.bytes + u64::from(size));
			let mut packet = p.data.delivery.on_sent(sent);
			p.data.congestion.on_sent(sent, &mut packet);
			packet
		});

		let packet = SentPacket {
			path_generation: p.data.generation(),
			largest_acked: sent.largest_acked,
			time_sent: now,
			size,
			ack_eliciting,
			congestion,
			retransmits: sent.retransmits,
			stream_frames: sent.stream_frames,
			bandwidth_probe: sent.bandwidth_probe,
			ecn: p.data.sending_ecn && !sent.off_path,
		};

		p.sent(space_id, exact_number, packet);
		p.stats.sent_packets += 1;
		if size != 0 {
			if ack_eliciting {
				p.spaces[space_id].time_of_last_ack_eliciting_packet = Some(now);
				p.tail_probe = sent.tail_probe;
				if space_id == SpaceId::Data {
					p.heard_since_sent = false;
					p.route.on_sent(now);
				}
				if conn.permit_idle_reset {
					conn.reset_idle_timeout(now, space_id);
				}
				conn.permit_idle_reset = false;
			}
			conn.set_loss_detection_timer(now, path);
			// The probe paces only the data path, which alone resends data to probe
			if R::id(path) == R::id(R::data_path(conn)) {
				conn.bandwidth_probe.on_transmit(size);
				if ack_eliciting && space_id == SpaceId::Data {
					conn.liveness.on_sent(now);
				}
			}
			if sent.bandwidth_probe {
				let stats = &mut conn.paths[path].stats;
				stats.sent_bandwidth_probes += 1;
				stats.sent_bandwidth_probe_bytes += u64::from(size);
			}
		}
	}

	/// Encrypt packet, returning the length of the packet and whether padding was added
	pub(super) fn finish<R: Route<Path = P>>(
		self,
		conn: &mut Conn<R>,
		now: Instant,
		buffer: &mut Vec<u8>,
	) -> (usize, bool) {
		let pad = buffer.len() < self.min_size;
		if pad {
			trace!("PADDING * {}", self.min_size - buffer.len());
			buffer.resize(self.min_size, 0);
		}

		let space = &conn.spaces[self.space];
		let crypto = space.crypto.as_ref().unwrap();
		let (header_crypto, packet_crypto) = (&*crypto.header.local, &*crypto.packet.local);

		debug_assert_eq!(packet_crypto.tag_len(), self.tag_len, "Mismatching crypto tag len");

		buffer.resize(buffer.len() + packet_crypto.tag_len(), 0);
		let encode_start = self.partial_encode.start;
		let packet_buf = &mut buffer[encode_start..];
		self.partial_encode.finish(
			packet_buf,
			header_crypto,
			Some((R::id(self.path), self.exact_number, packet_crypto)),
		);

		let len = buffer.len() - encode_start;
		conn.qlog
			.emit_packet_sent(self.exact_number, len, self.space, now, conn.orig_rem_cid);

		(len, pad)
	}
}
