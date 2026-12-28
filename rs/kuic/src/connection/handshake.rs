//! The handshake: moving CRYPTO data, installing and discarding keys, and applying the peer's transport parameters.

use std::{
	cmp, mem,
	net::{IpAddr, SocketAddr},
};

use bytes::{Bytes, BytesMut};
use tracing::{debug, trace, trace_span};

#[cfg(doc)]
use super::Connection;
use super::{
	Conn, args::ConnectionSide, error::Error, packet_crypto::PrevCrypto, receive::PacketTime, receive_timestamps,
	route::Route, timer::Timer,
};
use crate::{
	Duration, Instant, TransportError, VarInt,
	crypto::Keys,
	endpoint::Arrival,
	frame::{self, NewConnectionId},
	packet::{InitialPacket, SpaceId},
	path::Id as PathId,
	shared::EcnCodepoint,
	transport_parameters::TransportParameters,
};

/// Whose handshake CRYPTO a peer's packet showed is missing
#[derive(Debug, Clone, Copy)]
pub(super) enum Missing {
	/// Ours: the peer probed without moving its handshake forward
	Ours,
	/// The peer's: it sent what follows CRYPTO we never got
	Theirs,
}

pub(super) fn get_max_ack_delay(params: &TransportParameters) -> Duration {
	Duration::from_micros(params.max_ack_delay.0 * 1000)
}

/// What a packet's handling leaves for the datagram it came in
#[must_use]
pub(super) enum Step {
	/// Its next packet, if any
	Next,
	/// This packet completed the handshake having negotiated multipath: the rest waits until the
	/// connection moves to the many-path route
	Promote,
}

/// The rest of a datagram whose packet completed the handshake having negotiated multipath,
/// which [`Connection`] hands the connection once it moved to the many-path route
#[must_use]
pub(crate) struct Promote {
	pub(super) now: Instant,
	pub(super) arrival: Option<Arrival>,
	pub(super) remote: SocketAddr,
	pub(super) local_ip: Option<IpAddr>,
	pub(super) ecn: Option<EcnCodepoint>,
	/// The packets coalesced after that one
	pub(super) rest: Option<BytesMut>,
	pub(super) was_anti_amplification_blocked: bool,
}

/// Perform key updates this many packets before the AEAD confidentiality limit.
///
/// Chosen arbitrarily, intended to be large enough to prevent spurious connection loss.
const KEY_UPDATE_MARGIN: u64 = 10_000;

/// Compute the negotiated idle timeout based on local and remote max_idle_timeout transport parameters.
///
/// According to the definition of max_idle_timeout, a value of `0` means the timeout is disabled; see <https://www.rfc-editor.org/rfc/rfc9000#section-18.2-4.4.1.>
///
/// According to the negotiation procedure, either the minimum of the timeouts or one specified is used as the negotiated value; see <https://www.rfc-editor.org/rfc/rfc9000#section-10.1-2.>
///
/// Returns the negotiated idle timeout as a `Duration`, or `None` when both endpoints have opted out of idle timeout.
pub(super) fn negotiate_max_idle_timeout(x: Option<VarInt>, y: Option<VarInt>) -> Option<Duration> {
	match (x, y) {
		(Some(VarInt(0)) | None, Some(VarInt(0)) | None) => None,
		(Some(VarInt(0)) | None, Some(y)) => Some(Duration::from_millis(y.0)),
		(Some(x), Some(VarInt(0)) | None) => Some(Duration::from_millis(x.0)),
		(Some(x), Some(y)) => Some(Duration::from_millis(cmp::min(x, y).0)),
	}
}

impl<R: Route> Conn<R> {
	pub(super) fn set_key_discard_timer(&mut self, space: SpaceId) {
		let start = self
			.prev_crypto
			.as_ref()
			.expect("no previous keys")
			.end_packet
			.as_ref()
			.expect("update not acknowledged yet")
			.2;
		self.timers
			.set(Timer::KeyDiscard, start.saturating_add(self.max_pto(space) * 3));
	}

	pub(crate) fn handle_first_packet(
		&mut self,
		now: Instant,
		remote: SocketAddr,
		ecn: Option<EcnCodepoint>,
		packet_number: u64,
		packet: InitialPacket,
		remaining: Option<BytesMut>,
	) -> Result<Option<Promote>, Error> {
		let span = trace_span!("first recv");
		let _guard = span.enter();
		debug_assert!(self.side.is_server());
		// The endpoint already decrypted the payload, which cost it the AEAD tag the client sent
		let tag_len = self.spaces[SpaceId::Initial]
			.crypto
			.as_ref()
			.unwrap()
			.packet
			.remote
			.tag_len();
		let len = packet.header_data.len() + packet.payload.len() + tag_len;
		// The handshake runs on path 0
		let path = R::ZERO;
		self.paths[path].data.total_recvd = len as u64;

		self.state
			.handshake_mut()
			.expect("first packet must be delivered in Handshake state")
			.expected_token = packet.header.token.clone();

		self.on_packet_authenticated(
			PacketTime::live(now),
			path,
			SpaceId::Initial,
			ecn,
			Some(packet_number),
			false,
		);

		self.process_decrypted_packet(
			PacketTime::live(now),
			path,
			remote,
			R::local(self, path),
			Some(packet_number),
			packet.into(),
		)?;
		// The first packet can already close the connection, as a client's close sent before
		// its first flight reached us, which needs the bookkeeping of any other packet.
		self.finish_packet(now, path, remote, Ok(()), false);
		// A packet coalesced behind may complete the handshake, as a peer's Finished can, which
		// moves the connection with the rest of the datagram. The path took this datagram's
		// address, so all of it counts.
		if let Some(data) = remaining
			&& let Some(rest) = self.handle_coalesced(now, path, remote, R::local(self, path), ecn, data, true)
		{
			return Ok(Some(Promote {
				now,
				arrival: None,
				remote,
				local_ip: R::local(self, path),
				ecn,
				rest,
				was_anti_amplification_blocked: false,
			}));
		}

		let p = &mut self.paths[path];
		self.qlog
			.emit_recovery_metrics(p.pto_count, &mut p.data, now, self.orig_dst_cid);

		Ok(None)
	}

	pub(super) fn read_crypto(&mut self, space: SpaceId, crypto: &frame::Crypto) -> Result<(), TransportError> {
		let expected = if !self.state.is_handshake() {
			SpaceId::Data
		} else if self.highest_space == SpaceId::Initial {
			SpaceId::Initial
		} else {
			// On the server, self.highest_space can be Data after receiving the client's first
			// flight, but we expect Handshake CRYPTO until the handshake is complete.
			SpaceId::Handshake
		};
		// Handshake keys follow Initial keys, and 1-RTT payloads wait for the handshake,
		// so CRYPTO data cannot arrive from a later-than-expected space.
		debug_assert!(space <= expected, "received out-of-order CRYPTO data");

		let end = crypto.offset + crypto.data.len() as u64;
		if space < expected && end > self.spaces[space].crypto_stream.bytes_read() {
			debug!("received new {:?} CRYPTO data when expecting {:?}", space, expected);
			return Err(TransportError::PROTOCOL_VIOLATION(
				"new data at unexpected encryption level",
			));
		}

		let space_id = space;
		// A freed space reads as empty, so only empty CRYPTO data passed the check above
		let Some(space) = self.spaces.get_mut(space) else {
			return Ok(());
		};
		let max = end.saturating_sub(space.crypto_stream.bytes_read());
		if max > self.config.crypto_buffer_size as u64 {
			return Err(TransportError::CRYPTO_BUFFER_EXCEEDED(""));
		}

		space.crypto_stream.insert(crypto.offset, &crypto.data);

		while let Some(chunk) = space.crypto_stream.read(usize::MAX) {
			trace!("consumed {} CRYPTO bytes", chunk.len());
			if self.crypto.read_handshake(space_id, &chunk)? {
				self.streams.waits.handshake_data();
			}
		}

		Ok(())
	}

	pub(super) fn write_crypto(&mut self) {
		loop {
			let space = self.highest_space;
			let mut outgoing = Vec::new();
			if let Some(crypto) = self.crypto.write_handshake(&mut outgoing) {
				match space {
					SpaceId::Initial => {
						self.upgrade_crypto(SpaceId::Handshake, crypto);
					}
					SpaceId::Handshake => {
						self.upgrade_crypto(SpaceId::Data, crypto);
					}
					_ => unreachable!("got updated secrets during 1-RTT"),
				}
			}
			if outgoing.is_empty() {
				if space == self.highest_space {
					break;
				} else {
					// Keys updated, check for more data to send
					continue;
				}
			}
			let offset = self.spaces[space].crypto_offset;
			let outgoing = Bytes::from(outgoing);
			if let Some(state) = self.state.handshake_mut()
				&& space == SpaceId::Initial
				&& offset == 0
				&& self.side.is_client()
			{
				state.client_hello = Some(outgoing.clone());
			}
			trace!("wrote {} {:?} CRYPTO bytes", outgoing.len(), space);
			// TLS writes only at a level whose keys it just gave, which no discard has freed
			if let Some(packets) = self.spaces.get_mut(space) {
				packets.crypto_offset += outgoing.len() as u64;
				packets
					.pending
					.crypto
					.push_back(frame::Crypto { offset, data: outgoing });
			}
		}
	}

	/// Switch to stronger cryptography during handshake
	fn upgrade_crypto(&mut self, space: SpaceId, crypto: Keys) {
		debug_assert!(
			self.spaces[space].crypto.is_none(),
			"already reached packet space {space:?}"
		);
		trace!("{:?} keys ready", space);
		if space == SpaceId::Data {
			// Precompute the first key update
			self.next_crypto = Some(self.crypto.next_1rtt_keys().expect("handshake should be complete"));
		}

		// Keys arrive for a level before it can be discarded
		if let Some(packets) = self.spaces.get_mut(space) {
			packets.crypto = Some(crypto);
		}
		debug_assert!(space as usize > self.highest_space as usize);
		self.highest_space = space;
	}

	pub(super) fn discard_space(&mut self, now: Instant, space_id: SpaceId) {
		debug_assert!(space_id != SpaceId::Data);
		trace!("discarding {:?} keys", space_id);
		if space_id == SpaceId::Initial {
			// No longer needed
			if let ConnectionSide::Client { token, .. } = &mut self.side {
				*token = Bytes::new();
			}
		}
		if let Some(packets) = self.spaces.get_mut(space_id) {
			packets.discard();
		}
		// Only path 0 ran the handshake
		let path = R::ZERO;
		let p = &mut self.paths[path];
		let sent_packets = p.spaces[space_id].discard();
		for packet in sent_packets.into_values() {
			p.remove_in_flight(&packet);
		}
		// Once the handshake is confirmed, which discards its keys after the Initial ones, the path
		// keeps only its 1-RTT space. A Retry discards the Initial keys alone, and starts again.
		if space_id == SpaceId::Handshake && self.spaces[SpaceId::Initial].crypto.is_none() {
			self.spaces.end_handshake();
			p.spaces.end_handshake();
		}
		// Discarding keys is progress, so the backoff from probing the old space
		// must not delay the next one (RFC 9002 A.11). A client never resets it on
		// an Initial ACK, so this is where its handshake backoff ends.
		p.pto_count = 0;
		self.set_loss_detection_timer(now, path);
		// Paths besides path 0 may send once the handshake is confirmed, and carry data, as path 0
		// answers again: its backoff just ended
		if space_id == SpaceId::Handshake
			&& let Some(conn) = R::many(self)
		{
			conn.route.others_owe = true;
			conn.on_path_up(now, PathId::ZERO);
		}
	}

	/// Handle what a datagram held past the packet that completed the handshake, now the
	/// connection moved to this route, finishing as [`Self::handle_datagram`] would have
	pub(crate) fn resume(&mut self, promote: Promote) {
		let Promote {
			now,
			arrival,
			remote,
			local_ip,
			ecn,
			rest,
			was_anti_amplification_blocked,
		} = promote;
		// Only packets coalesced with the Finished share its arrival
		self.arrival = arrival;
		self.replay_early_1rtt(now);
		let step = self.replay_undecryptable(now);
		debug_assert!(matches!(step, Step::Next));
		if let Some(data) = rest {
			// The packet that completed the handshake came from path 0's address, as the
			// handshake accepts no other
			let promoted = self.handle_coalesced(now, R::ZERO, remote, local_ip, ecn, data, true);
			debug_assert!(promoted.is_none(), "the handshake completes once");
		}
		self.arrival = None;
		self.end_datagram(now, R::ZERO, was_anti_amplification_blocked);
	}

	/// Handle transport parameters received from the peer
	pub(super) fn handle_peer_params(&mut self, params: TransportParameters) -> Result<(), TransportError> {
		if Some(self.orig_rem_cid) != params.initial_src_cid
			|| (self.side.is_client()
				&& (Some(self.orig_dst_cid) != params.original_dst_cid || self.retry_src_cid != params.retry_src_cid))
		{
			return Err(TransportError::TRANSPORT_PARAMETER_ERROR("CID authentication failure"));
		}
		// RFC 10069 section 2.1: paths need connection IDs to tell them apart. An end that keeps
		// one path ignores the parameter, as it would any unknown one.
		if self.config.max_paths.is_some()
			&& params.initial_max_path_id.is_some()
			&& params.initial_src_cid.is_none_or(|cid| cid.is_empty())
		{
			return Err(TransportError::PROTOCOL_VIOLATION(
				"initial_max_path_id with an empty connection ID",
			));
		}

		self.set_peer_params(params);

		Ok(())
	}

	fn set_peer_params(&mut self, params: TransportParameters) {
		// Only path 0 runs the handshake that carries them
		let path = R::ZERO;
		self.streams.set_params(&params);
		self.idle_timeout = negotiate_max_idle_timeout(self.config.max_idle_timeout(), Some(params.max_idle_timeout));
		trace!("negotiated max idle timeout {:?}", self.idle_timeout);
		if let Some(info) = params.preferred_address {
			self.cids[path]
				.remote_mut()
				.insert(NewConnectionId {
					path: None,
					sequence: 1,
					id: info.connection_id,
					reset_token: info.stateless_reset_token,
					retire_prior_to: 0,
				})
				.expect("preferred address CID is the first received, and hence is guaranteed to be legal");
		}
		self.ack_frequency.peer_max_ack_delay = get_max_ack_delay(&params);
		// A timestamp costs at least a byte, so the MTU bounds how many one ACK can carry
		self.receive_timestamps = (params.max_receive_timestamps_per_ack.0 != 0).then(|| {
			receive_timestamps::Log::new(
				params.max_receive_timestamps_per_ack.0,
				params.receive_timestamps_exponent.0,
			)
		});
		self.peer_params = params;
		let data = &mut self.paths[path].data;
		let mtu = data.mtud.current_mtu();
		data.mtud.on_peer_max_udp_payload_size_received(
			u16::try_from(self.peer_params.max_udp_payload_size.into_inner()).unwrap_or(u16::MAX),
		);
		// A peer limit below the initial MTU shrinks the datagrams the controller sizes its
		// minimum window and pacing burst by
		if data.mtud.current_mtu() != mtu {
			data.congestion.on_mtu_update(data.mtud.current_mtu());
		}
	}

	pub(super) fn update_keys(&mut self, end_packet: Option<(R::Path, u64, Instant)>, remote: bool) {
		trace!("executing key update");
		// Generate keys for the key phase after the one we're switching to, store them in
		// `next_crypto`, make the contents of `next_crypto` current, and move the current keys into
		// `prev_crypto`.
		let new = self.crypto.next_1rtt_keys().expect("only called for `Data` packets");
		self.key_phase_size = new.local.confidentiality_limit().saturating_sub(KEY_UPDATE_MARGIN);
		let old = mem::replace(
			&mut self
				.spaces
				.data
				.crypto
				.as_mut()
				.unwrap() // safe because update_keys() can only be triggered by short packets
				.packet,
			mem::replace(self.next_crypto.as_mut().unwrap(), new),
		);
		self.spaces.data.sent_with_keys = 0;
		self.prev_crypto = Some(PrevCrypto {
			crypto: old,
			end_packet,
			update_unacked: remote,
		});
		self.key_phase = !self.key_phase;
		if let Some(conn) = R::many(self) {
			conn.paths.for_each_mut(|p| p.route.phase_start = None);
		}
	}
}
