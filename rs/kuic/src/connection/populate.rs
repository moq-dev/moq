//! Writing frames into a packet, acknowledgements included.

use std::{mem, net::SocketAddr};

use frame::StreamMetaVec;
use tracing::trace;

use super::{
	Conn,
	args::ConnectionSide,
	packet_builder::PacketBuilder,
	paths::{Challenge, Path, PathState, Report},
	receive_timestamps,
	route::{Paths, Route},
	spaces::{NumberSpace, ThinRetransmits},
	stats::FrameCounters,
	streams::StreamsState,
};
use crate::{
	Instant, MAX_CID_SIZE, VarInt,
	coding::BufMutExt,
	frame::{self, FrameStruct, NewConnectionId, NewToken},
	packet::SpaceId,
	path::Id as PathId,
	token::{Token, TokenPayload},
	transport_parameters::TransportParameters,
};

/// A 1-RTT packet of at least this size has room for the newest range of any acknowledgement:
/// the largest header and tag, and a PATH_ACK_ECN of one range with every field at its widest
pub(super) const MIN_ACKS_ALONE_SPACE: usize = 1 + MAX_CID_SIZE + 4 + 16 + 1 + 8 + 8 + 8 + 1 + 8 + 3 * 8;

#[derive(Default)]
pub(super) struct SentFrames {
	pub(super) retransmits: ThinRetransmits,
	pub(super) largest_acked: Option<u64>,
	pub(super) stream_frames: StreamMetaVec,
	/// Whether `stream_frames` only resend in-flight data, to probe for bandwidth
	pub(super) bandwidth_probe: bool,
	/// Whether the packet contains non-retransmittable frames (like datagrams)
	pub(super) non_retransmits: bool,
	pub(super) requires_padding: bool,
	/// Whether the packet carries the current path's PATH_CHALLENGE
	pub(super) path_challenge: bool,
	/// Whether the packet goes to an address off the path, unmarked for ECN
	pub(super) off_path: bool,
	/// Whether it carries a frame besides acknowledgements, as [`Conn::populate_packet`] wrote it
	pub(super) elicits: bool,
}

impl SentFrames {
	/// Returns whether the packet contains only ACKs
	pub(super) fn is_ack_only(&self, streams: &StreamsState) -> bool {
		self.largest_acked.is_some()
			&& !self.non_retransmits
			&& self.stream_frames.is_empty()
			&& self.retransmits.is_empty(streams)
	}
}

impl<R: Route> Conn<R> {
	/// Write the frames due into the packet `builder` builds, the connection's own only when its
	/// path carries data (`DATA`)
	pub(super) fn populate_packet<const DATA: bool>(
		&mut self,
		now: Instant,
		space_id: SpaceId,
		buf: &mut Vec<u8>,
		builder: &PacketBuilder<R::Path>,
		bandwidth_probe: bool,
	) -> SentFrames {
		let (max_size, pn, path) = (builder.max_size, builder.exact_number, builder.path);
		let mut sent = SentFrames::default();
		// A probe can fill its inflight allowance before reaching the peer's ACK threshold.
		// Waiting for the ACK timer would then measure the timer instead of the link.
		let probe_feedback = DATA
			&& space_id == SpaceId::Data
			&& self
				.bandwidth_probe
				.sampling(self.paths[path].spaces[space_id].largest_acked_packet)
			&& self.peer_supports_ack_frequency();
		// The ACK_FREQUENCY this packet carries, which every path's controller hears once the path
		// is no longer borrowed
		let mut ack_frequency_update = None;
		// A packet is built only in a space with keys, which no discard has freed
		let Some(space) = self.spaces.get_mut(space_id) else {
			return sent;
		};
		let p = &mut self.paths[path];
		let numbers = &mut p.spaces[space_id];

		let pre_payload_len = buf.len();
		// A packet planned as ACK-only skipped the limits on ack-eliciting packets, so it must
		// stay that way (RFC 9002 §7): every other frame waits for a packet the limits let through.
		let ack_eliciting = builder.ack_eliciting;

		// HANDSHAKE_DONE
		if DATA && ack_eliciting && mem::replace(&mut space.pending.handshake_done, false) {
			buf.write(frame::FrameType::HANDSHAKE_DONE);
			sent.retransmits.get_or_create().handshake_done = true;
			// This is just a u8 counter and the frame is typically just sent once
			self.stats.frame_tx.handshake_done = self.stats.frame_tx.handshake_done.saturating_add(1);
		}

		// A probe whose anti-amplification budget cannot carry the queued CRYPTO pings instead, or
		// it would go in flight eliciting nothing
		if ack_eliciting
			&& space_id != SpaceId::Data
			&& !space.pending.crypto.is_empty()
			&& max_size.saturating_sub(buf.len()) <= frame::Crypto::SIZE_BOUND
		{
			numbers.ping_pending = true;
		}

		// PING
		if ack_eliciting && mem::replace(&mut numbers.ping_pending, false) {
			trace!("PING");
			buf.write(frame::FrameType::PING);
			sent.non_retransmits = true;
			self.stats.frame_tx.ping += 1;
		}

		// IMMEDIATE_ACK
		if ack_eliciting && (mem::replace(&mut numbers.immediate_ack_pending, false) || probe_feedback) {
			trace!("IMMEDIATE_ACK");
			buf.write(frame::FrameType::IMMEDIATE_ACK);
			sent.non_retransmits = true;
			self.stats.frame_tx.immediate_ack += 1;
		}

		// ACK_FREQUENCY, ahead of the ACK, whose receive timestamps fill the space left
		if DATA
			&& ack_eliciting
			&& mem::replace(&mut space.pending.ack_frequency, false)
			&& let Some(request) =
				self.ack_frequency
					.request(&p.data, self.config.ack_frequency.as_ref(), &self.peer_params)
		{
			let sequence_number = self.ack_frequency.ack_frequency_sent(R::id(path), pn, request);
			trace!(?request, "ACK_FREQUENCY");

			// Each field is bounded well below 2^62: the thresholds by the configured VarInts,
			// MAX_THRESHOLD, or MAX_REORDERING, and the delay below 2^14 ms
			frame::AckFrequency {
				sequence: sequence_number,
				ack_eliciting_threshold: VarInt(request.ack_eliciting_threshold),
				request_max_ack_delay: VarInt(request.max_ack_delay.as_micros() as u64),
				reordering_threshold: VarInt(request.reordering_threshold),
			}
			.encode(buf);

			sent.retransmits.get_or_create().ack_frequency = true;

			ack_frequency_update = Some(request);
			self.stats.frame_tx.ack_frequency += 1;
		}

		// Only 1-RTT ACKs carry receive timestamps, and the Data space sends no 0-RTT ACK
		let timestamps = self.receive_timestamps.as_mut().filter(|_| space_id == SpaceId::Data);

		// After half the delay or enough non-eliciting packets, bundle an ACK ahead of STREAM
		// frames that would fill the packet. Reserve room for the first scheduled frame so a
		// full DATAGRAM never gives way to just an optional ACK and a PING.
		let acks_start = buf.len();
		let acks_end = if numbers.pending_acks.can_send() {
			Some(max_size)
		} else if space_id == SpaceId::Data
			&& ack_eliciting
			&& (numbers.pending_acks.maybe_ack_non_eliciting()
				|| numbers
					.pending_acks
					.held_since(now, self.ack_frequency.max_ack_delay / 2))
			&& numbers.pending_acks.can_send_with_other_frames()
		{
			let behind = self
				.streams
				.next_datagram()
				.unwrap_or(0)
				.max(frame::Stream::SIZE_BOUND + 1);
			max_size.checked_sub(behind).filter(|&end| end > buf.len())
		} else {
			None
		};
		if let Some(acks_end) = acks_end {
			let reserve = if ack_eliciting { (acks_end - buf.len()) / 2 } else { 0 };
			Self::try_populate_acks(
				now,
				Self::ack_path(path, space_id),
				p.receiving_ecn,
				timestamps,
				&mut sent,
				numbers,
				buf,
				&mut self.stats.frame_tx,
				acks_end,
				reserve,
				// A packet of ACKs alone has nothing else to carry
				space_id == SpaceId::Data && !ack_eliciting,
			);
		}

		// The abandoned paths send nothing more, so the data path acknowledges for them (RFC 10069
		// section 3.4.3): those due here, within half the room the frames that follow have left,
		// and the rest only bundled behind those frames
		if DATA
			&& space_id == SpaceId::Data
			&& let Some(conn) = R::many(self)
			&& conn.route.abandoned > 0
		{
			let reserve = if ack_eliciting { (max_size - buf.len()) / 2 } else { 0 };
			conn.populate_abandoned_acks(now, buf, max_size - reserve, true);
		}
		// What the acknowledgements took, which leaves the packet ACK-only if nothing else goes in
		let acks_len = buf.len() - acks_start;

		// A frame that rides along, such as the challenge an unvalidated path repeats, waits too
		if !ack_eliciting {
			return sent;
		}

		// PATH_CHALLENGE, repeated in every packet with other frames on an unvalidated path
		if buf.len() + 9 < max_size
			&& space_id == SpaceId::Data
			&& let Some(challenge) = self.paths[path].data.challenge
		{
			self.write_challenge::<DATA>(now, path, challenge, &mut sent, buf, max_size);
		}

		// PATH_RESPONSE, one for each challenge received on this path
		while buf.len() + 9 < max_size
			&& space_id == SpaceId::Data
			&& let current_local_ip = R::local(self, path)
			&& let p = &mut self.paths[path]
			&& let Some(token) = p.responses.pop_on_path(p.data.remote, current_local_ip)
		{
			sent.non_retransmits = true;
			sent.requires_padding = true;
			p.route.on_response_sent(pn);
			trace!("PATH_RESPONSE {:08x}", token);
			buf.write(frame::FrameType::PATH_RESPONSE);
			buf.write(token);
			self.stats.frame_tx.path_response += 1;
		}

		// This is path-local even on a backup. All application data here uses 1-RTT keys.
		if space_id == SpaceId::Data
			&& let data = &mut self.paths[path].data
			&& let Report::Pending(sequence) = data.report
			&& buf.len() + frame::ObservedAddress::SIZE_BOUND <= max_size
		{
			frame::ObservedAddress {
				sequence,
				// A dual-stack listener receives IPv4 peers as mapped IPv6 addresses.
				address: SocketAddr::new(data.remote.ip().to_canonical(), data.remote.port()),
			}
			.encode(buf);
			data.report = Report::Sent { sequence, packet: pn };
			sent.non_retransmits = true;
			self.stats.frame_tx.observed_address += 1;
		}

		// Everything that follows belongs to the connection, and goes on the data path alone, but
		// for the path's own ACK, which rides along when the path sends anyway
		if !DATA {
			let any_frames_sent = buf.len() - acks_len > pre_payload_len;
			sent.elicits = any_frames_sent;
			self.bundle_ack(now, path, space_id, any_frames_sent, &mut sent, buf, max_size);
			return sent;
		}
		let Some(space) = self.spaces.get_mut(space_id) else {
			return sent;
		};

		// CRYPTO
		while buf.len() + frame::Crypto::SIZE_BOUND < max_size {
			let Some(mut frame) = space.pending.crypto.pop_front() else {
				break;
			};

			// Calculate the maximum amount of crypto data we can store in the buffer.
			// Since the offset is known, we can reserve the exact size required to encode it.
			// For length we reserve 2bytes which allows to encode up to 2^14,
			// which is more than what fits into normally sized QUIC frames.
			let max_crypto_data_size = max_size
                - buf.len()
                - 1 // Frame Type
				- {
					debug_assert!(frame.offset <= VarInt::MAX.into_inner());
					// SAFETY: the debug assertion and protocol bound keep the offset in VarInt's range.
					VarInt::size(unsafe { VarInt::from_u64_unchecked(frame.offset) })
				}
                - 2; // Maximum encoded length for frame size, given we send less than 2^14 bytes

			let len = frame.data.len().min(2usize.pow(14) - 1).min(max_crypto_data_size);

			let data = frame.data.split_to(len);
			let truncated = frame::Crypto {
				offset: frame.offset,
				data,
			};
			trace!("CRYPTO: off {} len {}", truncated.offset, truncated.data.len());
			truncated.encode(buf);
			self.stats.frame_tx.crypto += 1;
			sent.retransmits.get_or_create().crypto.push_back(truncated);
			if !frame.data.is_empty() {
				frame.offset += len as u64;
				space.pending.crypto.push_front(frame);
			}
		}

		if space_id == SpaceId::Data {
			self.streams.write_control_frames(
				buf,
				&mut space.pending,
				&mut sent.retransmits,
				&mut self.stats.frame_tx,
				max_size,
			);
		}

		// NEW_CONNECTION_ID, and PATH_NEW_CONNECTION_ID for the other paths
		while let Some(&issued) = space.pending.new_cids.last() {
			// A path ID spent or abandoned since needs none, nor a connection ID the peer retired
			// since a lost packet carrying it queued it again
			let Some(cids) = R::path(issued.path)
				.filter(|&path| self.paths.get(path).is_none_or(Path::is_open))
				.and_then(|path| self.cids.get(path))
				.filter(|cids| cids.local.is_active(issued.sequence))
			else {
				space.pending.new_cids.pop();
				continue;
			};
			let frame = NewConnectionId {
				path: (issued.path != PathId::ZERO).then(|| issued.path.into()),
				sequence: issued.sequence,
				// A resend of one lost while its CIDs expired asks no more than its own sequence,
				// as RFC 9000 section 19.15 requires, and the peer retires it on receipt
				retire_prior_to: cids.local.retire_prior_to().min(issued.sequence),
				id: issued.id,
				reset_token: issued.reset_token,
			};
			if buf.len() + frame.size_bound() >= max_size {
				break;
			}
			space.pending.new_cids.pop();
			trace!(
				sequence = issued.sequence,
				id = %issued.id,
				"NEW_CONNECTION_ID"
			);
			frame.encode(buf);
			sent.retransmits.get_or_create().new_cids.push(issued);
			self.stats.frame_tx.new_connection_id += 1;
		}

		// RETIRE_CONNECTION_ID, and PATH_RETIRE_CONNECTION_ID for the other paths
		while let Some(&(retired, sequence)) = space.pending.retire_cids.last() {
			// An abandoned path's connection IDs of the peer's went with it, and a freed one's too
			if !R::path(retired).is_some_and(|path| {
				self.paths.get(path).is_none_or(Path::is_open)
					&& self.cids.get(path).is_some_and(|cids| cids.remote.is_some())
			}) {
				space.pending.retire_cids.pop();
				continue;
			}
			let frame = frame::RetireConnectionId {
				path: (retired != PathId::ZERO).then(|| retired.into()),
				sequence,
			};
			if buf.len() + frame.size_bound() >= max_size {
				break;
			}
			space.pending.retire_cids.pop();
			trace!(sequence, "RETIRE_CONNECTION_ID");
			frame.encode(buf);
			sent.retransmits.get_or_create().retire_cids.push((retired, sequence));
			self.stats.frame_tx.retire_connection_id += 1;
		}

		// NEW_TOKEN
		while let Some(remote_addr) = space.pending.new_tokens.pop() {
			debug_assert_eq!(space_id, SpaceId::Data);
			#[expect(clippy::panic, reason = "only servers enqueue NEW_TOKEN frames")]
			let ConnectionSide::Server { server_config } = &self.side else {
				panic!("NEW_TOKEN frames should not be enqueued by clients");
			};

			if !self
				.paths
				.fold(false, |any, p| any || (p.is_open() && p.data.remote == remote_addr))
			{
				// NEW_TOKEN frames contain tokens bound to a client's IP address, and are only
				// useful if used from the same IP address.  Thus, we abandon enqueued NEW_TOKEN
				// frames upon an path change. Instead, when the new path becomes validated,
				// NEW_TOKEN frames may be enqueued for the new path instead.
				continue;
			}

			let token = Token::new(
				TokenPayload::Validation {
					ip: remote_addr.ip(),
					issued: kio::clock::wall(),
				},
				&mut self.rng,
			);
			// The connection only started on a config with a token key.
			let Some(token_key) = server_config.token_key.as_deref() else {
				break;
			};
			let new_token = NewToken {
				token: token.encode(token_key).into(),
			};

			if buf.len() + new_token.size() >= max_size {
				space.pending.new_tokens.push(remote_addr);
				break;
			}

			new_token.encode(buf);
			sent.retransmits.get_or_create().new_tokens.push(remote_addr);
			self.stats.frame_tx.new_token += 1;
		}

		// The multipath frames (RFC 10069 section 4), which the many-path route keeps apart from
		// `sent` until the packet is acknowledged or lost
		if space_id == SpaceId::Data
			&& let Some(conn) = R::many(self)
			&& conn.route.pending.due()
		{
			sent.non_retransmits |= conn.populate_multipath(R::id(path), pn, buf, max_size);
		}

		// STREAM and DATAGRAM, interleaved in schedule order
		if space_id == SpaceId::Data {
			let datagrams = self.streams.write_frames(
				buf,
				pre_payload_len..max_size,
				self.config.send_fairness,
				&mut sent.stream_frames,
			);
			sent.non_retransmits |= datagrams > 0;
			// Only a packet with nothing new to send probes, so its STREAM frames are all
			// duplicates
			if bandwidth_probe {
				debug_assert!(sent.stream_frames.is_empty());
				sent.stream_frames = self.bandwidth_probe.write(
					&self.paths[path].spaces[space_id].sent_packets,
					&self.streams,
					buf,
					max_size,
				);
				debug_assert!(
					!sent.stream_frames.is_empty(),
					"a probe found no in-flight data to resend"
				);
				sent.bandwidth_probe = true;
			}
			self.stats.frame_tx.stream += sent.stream_frames.len() as u64;
			self.stats.frame_tx.datagram += datagrams;
		}

		// Bundle the ACK with the other frames when there is room for it
		let any_frames_sent = buf.len() - acks_len > pre_payload_len;
		sent.elicits = any_frames_sent;
		self.bundle_ack(now, path, space_id, any_frames_sent, &mut sent, buf, max_size);
		if DATA
			&& any_frames_sent
			&& space_id == SpaceId::Data
			&& let Some(conn) = R::many(self)
			&& conn.route.abandoned > 0
		{
			conn.populate_abandoned_acks(now, buf, max_size, false);
		}

		if let Some(request) = ack_frequency_update {
			self.paths.for_each_mut(|p| request.apply(&mut p.data));
		}
		sent
	}

	/// The path a packet on `path` in `space` acknowledges with a PATH_ACK, or `None` for an ACK
	///
	/// Path 0 keeps acknowledging with ACK, which RFC 10069 section 2.3 still lets it, so a
	/// connection that negotiated multipath sends what it would without until it opens a path.
	#[inline(always)]
	pub(super) fn ack_path(path: R::Path, space: SpaceId) -> Option<PathId> {
		(space == SpaceId::Data && path != R::ZERO).then(|| R::id(path))
	}

	/// Write `path`'s PATH_CHALLENGE, for which the packet has room, unless a DATAGRAM goes first
	///
	/// Out of line, as only an unvalidated path has one.
	#[cold]
	#[inline(never)]
	fn write_challenge<const DATA: bool>(
		&mut self,
		now: Instant,
		path: R::Path,
		challenge: Challenge,
		sent: &mut SentFrames,
		buf: &mut Vec<u8>,
		max_size: usize,
	) {
		// Even without one: a batch's first datagram sets the size of the rest, and a challenge in
		// one shorter than `min_mtu` would not validate the path's MTU
		sent.requires_padding = true;
		// The anti-amplification budget still counts nothing of the batch in `buf`, which this
		// packet ends at `max_size` and its tag
		let tag_len = self.spaces[SpaceId::Data]
			.crypto
			.as_ref()
			.unwrap()
			.packet
			.local
			.tag_len();
		let batch = (max_size + tag_len) as u64;
		// A repeat gives way to a DATAGRAM, which cannot be split, that fits only without it, but
		// not with the last the address may be sent: the challenge before could be lost
		if DATA
			&& challenge.repeat_at.is_some_and(|at| now < at)
			&& !self.paths[path]
				.data
				.anti_amplification_blocked(batch + u64::from(self.config.min_mtu))
			&& self
				.streams
				.next_datagram()
				.is_some_and(|frame| (max_size - 8..=max_size).contains(&(buf.len() + frame)))
		{
			return;
		}
		self.paths[path].data.challenge = Some(Challenge {
			// No longer due, so a packet goes out solely for it at most once
			repeat_at: Some(now.saturating_add(self.pto(path, SpaceId::Data))),
			..challenge
		});
		sent.non_retransmits = true;
		sent.path_challenge = true;
		trace!("PATH_CHALLENGE {:08x}", challenge.token);
		buf.write(frame::FrameType::PATH_CHALLENGE);
		buf.write(challenge.token);
		self.stats.frame_tx.path_challenge += 1;
	}

	/// Bundle `path`'s ACK with the other frames of its packet, when `any_frames_sent` and there
	/// is room
	///
	/// This reuses the encryption and protocol overhead, but an ACK for each incoming packet would
	/// waste the peer's resources, so `next_bundled_ack_time` spaces out 1-RTT ACKs sent this way:
	/// the handshake spaces acknowledge every packet at once anyway.
	#[inline(always)]
	#[expect(clippy::too_many_arguments, reason = "the packet being built, passed through")]
	fn bundle_ack(
		&mut self,
		now: Instant,
		path: R::Path,
		space_id: SpaceId,
		any_frames_sent: bool,
		sent: &mut SentFrames,
		buf: &mut Vec<u8>,
		max_size: usize,
	) {
		let timestamps = self.receive_timestamps.as_mut().filter(|_| space_id == SpaceId::Data);
		let p = &mut self.paths[path];
		if any_frames_sent
			&& sent.largest_acked.is_none()
			&& (space_id != SpaceId::Data || p.next_bundled_ack_time.is_some_and(|time| time <= now))
			&& p.spaces[space_id].pending_acks.can_send_with_other_frames()
		{
			Self::try_populate_acks(
				now,
				Self::ack_path(path, space_id),
				p.receiving_ecn,
				timestamps,
				sent,
				&mut p.spaces[space_id],
				buf,
				&mut self.stats.frame_tx,
				max_size,
				0,
				false,
			);
		}
	}

	/// An ack-eliciting packet in which none of the frames planned for it went, but ACKs maybe: it
	/// carries a PING when one fits, and otherwise goes as the packet of ACKs alone it is
	#[cold]
	#[inline(never)]
	pub(super) fn planned_frames_missing(
		&mut self,
		sent: &mut SentFrames,
		buf: &mut Vec<u8>,
		builder: &mut PacketBuilder<R::Path>,
	) {
		if buf.len() < builder.max_size {
			trace!("PING, as nothing planned went in");
			buf.write(frame::FrameType::PING);
			sent.non_retransmits = true;
			sent.elicits = true;
			self.stats.frame_tx.ping += 1;
		} else {
			trace!("ACKs alone, as nothing planned went in");
			builder.ack_eliciting = false;
		}
	}

	/// Whether `path`'s own acknowledgement in `space_id` fits `room` bytes of frames: its newest
	/// range at least, which is what it leaves out its oldest to fit as
	fn ack_fits(&self, now: Instant, path: R::Path, space_id: SpaceId, room: usize) -> bool {
		let p = &self.paths[path];
		let numbers = &p.spaces[space_id];
		let Some(newest) = numbers.pending_acks.ranges().iter().next_back() else {
			return false;
		};
		let ecn = p.receiving_ecn.then_some(&numbers.ecn_counters);
		let delay = Self::ack_delay_field(now, numbers);
		frame::Ack::newest_size(Self::ack_path(path, space_id), delay, newest, ecn) <= room
	}

	/// The room for frames in a 1-RTT packet on `path` of `size` bytes, given its header and tag
	pub(super) fn room_1rtt(&self, path: R::Path, cid_len: usize, size: usize) -> usize {
		size.saturating_sub(self.predict_1rtt_overhead(path, cid_len))
	}

	/// Whether a packet of ACKs alone on `path` with `room` bytes of frames carries one of the
	/// acknowledgements due there, its own or, on the data path, an abandoned path's, which only
	/// the data path writes, so it never goes out empty
	#[cold]
	#[inline(never)]
	pub(super) fn acks_fit_alone<const DATA: bool>(&self, now: Instant, path: R::Path, room: usize) -> bool {
		let numbers = &self.paths[path].spaces[SpaceId::Data];
		(numbers.pending_acks.can_send() && self.ack_fits(now, path, SpaceId::Data, room))
			|| (DATA
				&& R::many_ref(self).is_some_and(|conn| conn.route.abandoned > 0 && conn.abandoned_acks_fit(now, room)))
	}

	/// Write an ACK, or a PATH_ACK of `path`, of the most of `ranges`, the newest, that end by
	/// `max_size`, and whether even the newest one did
	#[cold]
	#[inline(never)]
	fn write_newest_acks(
		path: Option<PathId>,
		delay: u64,
		ranges: &crate::range_set::ArrayRangeSet,
		ecn: Option<&frame::EcnCounts>,
		buf: &mut Vec<u8>,
		max_size: usize,
	) -> bool {
		let start = buf.len();
		let write = |keep: usize, buf: &mut Vec<u8>| {
			let mut newest = crate::range_set::ArrayRangeSet::new();
			for range in ranges.iter().rev().take(keep) {
				newest.insert(range);
			}
			match path {
				Some(path) => frame::PathAck::encode(path, delay, &newest, ecn, buf),
				None => frame::Ack::encode(delay, &newest, ecn, false, buf),
			}
			buf.len() <= max_size
		};
		// The most that fit, by bisection, as each range adds bytes
		let (mut fits, mut over) = (0, ranges.len() + 1);
		while over - fits > 1 {
			let keep = (fits + over) / 2;
			let fit = write(keep, buf);
			buf.truncate(start);
			match fit {
				true => fits = keep,
				false => over = keep,
			}
		}
		fits > 0 && write(fits, buf)
	}

	/// The ACK Delay field for `space`'s acknowledgements now, scaled by the exponent advertised
	#[inline(always)]
	pub(super) fn ack_delay_field(now: Instant, space: &NumberSpace) -> u64 {
		let delay_micros = space.pending_acks.ack_delay(now).as_micros() as u64;
		// TODO: This should come from `transport::Config` if that gets configurable.
		let ack_delay_exp = TransportParameters::default().ack_delay_exponent;
		delay_micros >> ack_delay_exp.into_inner()
	}

	/// Tries to write pending ACKs into a buffer if there is enough space.
	///
	/// If the ACK frame does not fit into the buffer, the ACK frame will not
	/// be sent at all.
	///
	/// This method assumes ACKs are pending, and should only be called if
	/// `!PendingAcks::ranges().is_empty()` returns `true`.
	///
	/// Receive timestamps leave `reserve` bytes free for the frames that follow. With `trim`, as for
	/// a packet of ACKs alone or an abandoned path's due PATH_ACK, it leaves out its oldest ranges
	/// to fit rather than go missing.
	#[expect(
		clippy::too_many_arguments,
		reason = "an associated function, so a caller can lend it disjoint fields of the connection"
	)]
	pub(super) fn try_populate_acks(
		now: Instant,
		path: Option<PathId>,
		receiving_ecn: bool,
		timestamps: Option<&mut receive_timestamps::Log>,
		sent: &mut SentFrames,
		space: &mut NumberSpace,
		buf: &mut Vec<u8>,
		stats: &mut FrameCounters,
		max_size: usize,
		reserve: usize,
		trim: bool,
	) {
		debug_assert!(!space.pending_acks.ranges().is_empty());

		let ecn = if receiving_ecn { Some(&space.ecn_counters) } else { None };

		let delay_micros = space.pending_acks.ack_delay(now).as_micros() as u64;
		// TODO: This should come from `transport::Config` if that gets configurable.
		let delay = delay_micros >> TransportParameters::default().ack_delay_exponent.into_inner();

		trace!("ACK {:?}, Delay = {}us", space.pending_acks.ranges(), delay_micros);

		let no_acks_len = buf.len();
		let ranges = space.pending_acks.ranges();
		// Timestamps fill the space left after the ranges, rather than a packet of their own
		let mut report = timestamps.as_deref().is_some_and(|log| log.any(ranges));
		match path {
			// Only path 0's ACKs carry receive timestamps, as this end sends no
			// PATH_ACK_RECEIVE_TIMESTAMPS
			Some(path) => frame::PathAck::encode(path, delay as _, ranges, ecn, buf),
			None => frame::Ack::encode(delay as _, ranges, ecn, report, buf),
		}
		// The Receive Timestamps field takes a byte for its count at least; with no room for it,
		// the ACK goes without the field
		let room = max_size.saturating_sub(reserve).saturating_sub(buf.len());
		if report && room == 0 {
			// Only path 0's plain ACK reports them, which this re-encodes as one
			debug_assert!(path.is_none(), "receive timestamps on a PATH_ACK");
			report = false;
			buf.truncate(no_acks_len);
			frame::Ack::encode(delay as _, ranges, ecn, false, buf);
		}
		if buf.len() > max_size {
			// Too many ranges for the room: the newest that fit go alone (RFC 9000 section 13.2.4),
			// unless not even the newest does, so a peer's gaps never keep an ACK from its packet
			buf.truncate(no_acks_len);
			if !trim || !Self::write_newest_acks(path, delay, ranges, ecn, buf, max_size) {
				return;
			}
			if let Some(log) = timestamps {
				log.clear();
			}
			sent.largest_acked = space.pending_acks.ranges().max();
			stats.acks += 1;
			return;
		}
		if let Some(log) = timestamps {
			if report {
				log.encode(ranges, room, buf);
			}
			log.clear();
		}
		sent.largest_acked = space.pending_acks.ranges().max();
		stats.acks += 1;
	}
}
