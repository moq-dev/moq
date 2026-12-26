//! Acting on the frames of a decrypted packet.

use std::{
	mem,
	net::{IpAddr, SocketAddr},
};

use tracing::{debug, trace, trace_span};

use super::{
	Conn,
	args::ConnectionSide,
	handshake::Missing,
	paths::same_local,
	receive::PacketTime,
	route::{Paths, Route},
	state::Phase,
	timer::PathTimer,
};
use crate::{
	Dir, Frame, MAX_STREAM_COUNT, TransportError,
	frame::{self, Close, NewToken},
	packet::{Packet, SpaceId},
	path::Id as PathId,
};

impl<R: Route> Conn<R> {
	/// Process an Initial or Handshake packet payload
	pub(super) fn process_early_payload(
		&mut self,
		time: PacketTime,
		path: R::Path,
		packet: Packet,
	) -> Result<(), TransportError> {
		debug_assert_ne!(packet.header.space(), SpaceId::Data);
		let space = packet.header.space();
		let read = self.spaces[space].crypto_stream.bytes_read();
		let mut ack_eliciting = false;
		// RFC 10069 section 4 refuses its frames outside 1-RTT packets: decoded, they fall to the
		// catch-all below, rather than read as unknown types
		for result in frame::Iter::new(packet.payload.freeze(), self.multipath_frames())? {
			let frame = result?;
			let span = match frame {
				Frame::Padding => continue,
				_ => Some(trace_span!("frame", ty = %frame.ty())),
			};

			self.stats.frame_rx.record(&frame);
			if let Some(conn) = R::many(self) {
				conn.route.frame_rx.record(&frame);
			}

			let _guard = span.as_ref().map(|x| x.enter());
			ack_eliciting |= frame.is_ack_eliciting();

			// Process frames
			match frame {
				Frame::Padding | Frame::Ping => {}
				Frame::Crypto(frame) => {
					self.read_crypto(packet.header.space(), &frame)?;
				}
				Frame::Ack(ack) if ack.timestamps.is_none() => {
					self.on_ack_received(time, path, packet.header.space(), ack)?;
				}
				// Per RFC 9000 §12.4 Table 3, only a CONNECTION_CLOSE frame of type 0x1c may
				// appear in Initial or Handshake packets. An application close (0x1d) falls
				// through to the catch-all arm below.
				Frame::Close(reason @ Close::Connection(_)) => {
					self.lose(reason.into());
					self.state.start_draining(false);
					return Ok(());
				}
				_ => {
					let mut err = TransportError::PROTOCOL_VIOLATION("illegal frame type in handshake");
					err.frame = Some(frame.ty());
					return Err(err);
				}
			}
		}

		if ack_eliciting {
			// In the initial and handshake spaces, ACKs must be sent immediately
			self.paths[path].spaces[space].pending_acks.set_immediate_ack_required();
			// A peer probing without moving its handshake forward, by repeating its CRYPTO or
			// with a PING, is missing some of ours (RFC 9002 §6.2.3)
			if self.spaces[space].crypto_stream.bytes_read() == read {
				self.recover_crypto_early(time.now, path, Missing::Ours);
			}
		} else if space == SpaceId::Handshake
			&& self.side.is_server()
			&& let Phase::Handshake(state) = self.state.phase()
			&& !state.ack_heard
			&& !self.paths[path].spaces[space].has_in_flight()
			&& self.spaces[space].pending.crypto.is_empty()
		{
			// A client's ACK-only packet before its Finished, leaving it holding our whole flight,
			// such as its answer to our PING. We have nothing left to send that would carry an
			// ACK, and until we acknowledge one of its Handshake packets it cannot declare a lost
			// Finished lost, and keeps its PTO backed off as if we had not validated its address
			// (RFC 9002 §6.2.1, §6.2.2.1), which can hold the Finished past a handshake timeout.
			// RFC 9000 §13.2.1 forbids answering a non-ack-eliciting packet with another, so the
			// ACK rides with a PING; the exchange ends once the client acknowledges one.
			let numbers = &mut self.paths[path].spaces[space];
			numbers.pending_acks.set_immediate_ack_required();
			numbers.ping_pending = true;
		}

		self.write_crypto();
		Ok(())
	}

	pub(super) fn process_payload(
		&mut self,
		time: PacketTime,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		number: u64,
		packet: Packet,
	) -> Result<(), TransportError> {
		let now = time.now;
		let payload = packet.payload.freeze();
		// Earned before anything this packet carries is charged against the cap, and granted now:
		// the refill retires the credit deadline, so a later timeout would not grant it.
		if self.streams.grant_receive_rate(now) {
			self.spaces.data.pending.max_data = true;
		}
		let mut is_probing_packet = true;
		let mut close = None;
		// No larger than the datagram that carried it, all its address is known to have sent:
		// credited to the first PATH_CHALLENGE alone, so more of them in one packet earn no more
		let mut packet_len = (packet.header_data.len() + payload.len()) as u64;
		let mut ack_eliciting = false;
		let mut frames = frame::Iter::new(payload, self.multipath_frames())?;
		while let Some((result, frame_size)) = frames.next_with_size() {
			let frame = result?;
			let span = match frame {
				Frame::Padding => continue,
				_ => Some(trace_span!("frame", ty = %frame.ty())),
			};

			self.stats.frame_rx.record(&frame);
			// Crypto, Stream and Datagram frames are special cased in order no pollute
			// the log with payload data
			match &frame {
				Frame::Crypto(f) => {
					trace!(offset = f.offset, len = f.data.len(), "got crypto frame");
				}
				Frame::Stream(f) => {
					trace!(id = %f.id, offset = f.offset, len = f.data.len(), fin = f.fin, "got stream frame");
				}
				Frame::Datagram(f) => {
					trace!(len = f.data.len(), "got datagram frame");
				}
				f => {
					trace!("got frame {:?}", f);
				}
			}

			let _guard = span.as_ref().map(|x| x.enter());
			ack_eliciting |= frame.is_ack_eliciting();
			// Check whether this could be a probing packet
			match frame {
				Frame::Padding
				| Frame::PathChallenge(_)
				| Frame::PathResponse(_)
				| Frame::NewConnectionId(_)
				| Frame::ObservedAddress(_) => {}
				_ => {
					is_probing_packet = false;
				}
			}
			match frame {
				Frame::Crypto(frame) => {
					self.read_crypto(SpaceId::Data, &frame)?;
				}
				Frame::Stream(frame) => {
					if self.streams.received(frame, &mut self.spaces.data.pending)? {
						self.spaces.data.pending.max_data = true;
					}
				}
				Frame::Ack(ack) => {
					// Only 1-RTT packets carry receive timestamps, and only to a peer that asked
					if ack.timestamps.is_some()
						&& (!packet.header.is_short() || self.config.receive_timestamps.is_none())
					{
						return Err(TransportError::PROTOCOL_VIOLATION("unexpected receive timestamps"));
					}
					// Path 0's, whichever path it came on (RFC 10069 section 2.3)
					self.on_ack_received(time, R::ZERO, SpaceId::Data, ack)?;
				}
				Frame::Padding | Frame::Ping => {}
				Frame::Close(reason) => {
					close = Some(reason);
				}
				Frame::PathChallenge(token) => {
					let current_local_ip = R::local(self, path);
					let p = &mut self.paths[path];
					p.responses.push(
						number,
						token,
						remote,
						local_ip,
						p.data.remote,
						current_local_ip,
						mem::take(&mut packet_len),
					);
					if remote == p.data.remote && same_local(local_ip, current_local_ip) {
						// PATH_CHALLENGE on active path, possible off-path packet forwarding
						// attack. Send a non-probing packet on it to recover it.
						let ack_frequency = self.peer_supports_ack_frequency();
						let numbers = &mut self.paths[path].spaces[self.highest_space];
						match ack_frequency {
							true => numbers.immediate_ack_pending = true,
							false => numbers.ping_pending = true,
						}
					}
				}
				Frame::PathResponse(token) => self.received_path_response(now, path, remote, local_ip, token),
				Frame::MaxData(bytes) => {
					self.streams.received_max_data(bytes);
				}
				Frame::MaxStreamData { id, offset } => {
					self.streams
						.received_max_stream_data(id, offset, &mut self.spaces.data.pending)?;
				}
				Frame::MaxStreams { dir, count } => {
					self.streams.received_max_streams(dir, count)?;
				}
				Frame::ResetStream(frame) => {
					if frame.reliable_size.is_some() && !self.config.reset_stream_at {
						// We never advertised it, so it is an unknown frame type
						let mut err = TransportError::FRAME_ENCODING_ERROR("unsupported RESET_STREAM_AT");
						err.frame = Some(frame::FrameType::RESET_STREAM_AT);
						return Err(err);
					}
					if self.streams.received_reset(frame, &mut self.spaces.data.pending)? {
						self.spaces.data.pending.max_data = true;
					}
				}
				Frame::DataBlocked { offset } => {
					debug!(offset, "peer claims to be blocked at connection level");
				}
				Frame::StreamDataBlocked { id, offset } => {
					if id.initiator() == self.side.side() && id.dir() == Dir::Uni {
						debug!("got STREAM_DATA_BLOCKED on send-only {}", id);
						return Err(TransportError::STREAM_STATE_ERROR(
							"STREAM_DATA_BLOCKED on send-only stream",
						));
					}
					debug!(
						stream = %id,
						offset, "peer claims to be blocked at stream level"
					);
				}
				Frame::StreamsBlocked { dir, limit } => {
					if limit > MAX_STREAM_COUNT {
						return Err(TransportError::FRAME_ENCODING_ERROR("unrepresentable stream limit"));
					}
					debug!("peer claims to be blocked opening more than {} {} streams", limit, dir);
				}
				Frame::StopSending(frame::StopSending { id, error_code }) => {
					if let Some(reliable_size) =
						self.streams
							.received_stop_sending(id, error_code, &mut self.spaces.data.pending)?
					{
						self.spaces.data.pending.reset_stream.insert(id, reliable_size);
					}
				}
				// RFC 10069's PATH_ forms name the path, which ours never do for path 0 but a peer's
				// may; the RFC 9000 forms are path 0's (section 3.2)
				Frame::RetireConnectionId(frame::RetireConnectionId { path, sequence }) => {
					let retired = match path {
						None => R::ZERO,
						Some(id) => self.path_named(id)?,
					};
					self.received_retire_cid(now, retired, sequence)?;
				}
				Frame::NewConnectionId(frame) => {
					trace!(
						path = ?frame.path,
						sequence = frame.sequence,
						id = %frame.id,
						retire_prior_to = frame.retire_prior_to,
					);
					// RFC 9000 section 9.1 counts NEW_CONNECTION_ID as probing, not RFC 10069's
					// PATH_NEW_CONNECTION_ID, which names a path of its own
					let issued = match frame.path {
						None => R::ZERO,
						Some(id) => {
							is_probing_packet = false;
							self.path_named(id)?
						}
					};
					self.received_new_cid(now, issued, frame)?;
				}
				Frame::NewToken(NewToken { token }) => {
					let ConnectionSide::Client {
						token_store,
						server_name,
						..
					} = &self.side
					else {
						return Err(TransportError::PROTOCOL_VIOLATION("client sent NEW_TOKEN"));
					};
					if token.is_empty() {
						return Err(TransportError::FRAME_ENCODING_ERROR("empty token"));
					}
					trace!("got new token");
					// Kept past the connection, so it holds only its own bytes
					token_store.insert(server_name, token.to_vec().into());
				}
				Frame::Datagram(datagram) => {
					// Refused before the rate cap is asked, which would otherwise drop it as if
					// lost once spent (RFC 9221 section 3)
					let Some(window) = self.config.datagram.receive_buffer else {
						return Err(TransportError::PROTOCOL_VIOLATION("unexpected DATAGRAM frame"));
					};
					// The transport parameter limits the encoded frame size, not its heap usage.
					if frame_size > window.min(u16::MAX.into()) {
						return Err(TransportError::PROTOCOL_VIOLATION("oversized datagram"));
					}
					if !self.streams.admit_datagram(datagram.data.len()) {
						debug!("dropping datagram past the receive rate cap");
						continue;
					}
					if self.datagrams.received(&datagram.data, window) {
						self.streams.waits.wake_datagram();
					}
				}
				Frame::ObservedAddress(report) => {
					use crate::transport_parameters::AddressDiscovery;
					if !matches!(
						self.config.address_discovery.resolve(self.side.is_server()),
						Some(AddressDiscovery::Receive | AddressDiscovery::Both)
					) {
						return Err(TransportError::PROTOCOL_VIOLATION("unsolicited OBSERVED_ADDRESS"));
					}
					if path == R::ZERO && self.observed.is_none_or(|prev| report.sequence > prev.sequence) {
						let previous = self.observed.replace(report);
						if previous.is_none_or(|prev| prev.address != report.address) {
							self.streams.waits.observed_address.wake();
						}
					}
				}
				Frame::AckFrequency(ack_frequency) => {
					if !self.ack_frequency.ack_frequency_received(&ack_frequency)? {
						// The AckFrequency frame is stale (we have already received a more recent one)
						continue;
					}

					// It governs every path's acknowledgements, which this frame, only ever in the Data
					// space, names none of, and our `max_ack_delay` has been updated, so each path's
					// associated timeout may need adjusting
					let max_ack_delay = self.ack_frequency.max_ack_delay;
					self.paths.for_each_mut(|p| {
						let pending_acks = &mut p.spaces[SpaceId::Data].pending_acks;
						pending_acks.set_ack_frequency_params(&ack_frequency);
						if let Some(timeout) = pending_acks.max_ack_delay_timeout(max_ack_delay) {
							p.timers.set(PathTimer::MaxAckDelay, timeout);
						}
					});
				}
				Frame::ImmediateAck => {
					// This frame can only be sent in the Data space
					self.paths[path].spaces[SpaceId::Data]
						.pending_acks
						.set_immediate_ack_required();
					// A probe's prompt answer asks for one too when we need proof the peer hears us,
					// so an idle link settles both directions within a round trip
					if R::id(path) == R::id(R::data_path(self))
						&& self.peer_supports_ack_frequency()
						&& self.wants_proof(now)
					{
						self.paths[path].spaces[SpaceId::Data].immediate_ack_pending = true;
					}
				}
				Frame::HandshakeDone => {
					if self.side.is_server() {
						return Err(TransportError::PROTOCOL_VIOLATION("client sent HANDSHAKE_DONE"));
					}
					// The client discards its Initial keys when it first sends a Handshake packet (RFC
					// 9001 section 4.9.1), which it never does once the Handshake keys go here, so a
					// server that sends this first must not leave them held for the connection's life
					if self.spaces[SpaceId::Initial].crypto.is_some() {
						self.discard_space(now, SpaceId::Initial);
					}
					if self.spaces[SpaceId::Handshake].crypto.is_some() {
						self.discard_space(now, SpaceId::Handshake);
						if let Some(conn) = R::many(self) {
							let mut path = PathId::ZERO;
							while let Some(id) = conn.paths.after(path) {
								conn.start_path(now, id);
								path = id;
							}
						}
					}
					self.streams.waits.confirmed();
					// A path opened before now may send at last (`Self::sends_on`)
					if self.paths.len() > 1 {
						self.streams.waits.wake_transmit();
					}
					trace!("handshake confirmed");
				}
				// `frame::Iter` decodes RFC 10069's frames only on a connection that negotiated
				// multipath, which runs the many-path route by then. PATH_ACK needs dropping, so its
				// arm moves it out (see `Frame`).
				Frame::PathAck(ack) => {
					// Its receive timestamps, like an ACK's, only to an end that asked for them, and
					// no more than it asked for. Their deltas are dropped until per-path timestamps
					// land.
					if let Some(count) = ack.timestamps {
						let Some(max) = self.config.receive_timestamps else {
							return Err(TransportError::PROTOCOL_VIOLATION("unexpected receive timestamps"));
						};
						if count > max.get() {
							return Err(TransportError::PROTOCOL_VIOLATION("too many receive timestamps"));
						}
					}
					let acked = self.path_named(ack.path)?;
					self.on_ack_received(time, acked, SpaceId::Data, ack.into())?;
				}
				Frame::PathAbandon(frame) => {
					let conn = Self::multipath_conn(R::many(self))?;
					conn.route.frame_rx.path_abandon += 1;
					let abandoned = conn.frame_path(frame.path)?;
					conn.received_path_abandon(now, abandoned, frame.error_code)?;
				}
				Frame::PathStatus(frame) => {
					let conn = Self::multipath_conn(R::many(self))?;
					conn.route.frame_rx.path_status += 1;
					let path = conn.frame_path(frame.path)?;
					conn.received_path_status(path, frame.sequence, frame.status);
				}
				Frame::MaxPathId(max) => {
					let conn = Self::multipath_conn(R::many(self))?;
					conn.route.frame_rx.max_path_id += 1;
					conn.received_max_path_id(now, max)?;
				}
				Frame::PathsBlocked(max) => {
					// Informational: this end raises its limit as it frees paths,
					// whatever the peer asks (RFC 10069 section 4.7)
					let conn = Self::multipath_conn(R::many(self))?;
					conn.route.frame_rx.paths_blocked += 1;
					conn.frame_path(max)?;
					debug!(%max, "peer is blocked opening paths");
				}
				Frame::PathCidsBlocked { path: blocked, next } => {
					let conn = Self::multipath_conn(R::many(self))?;
					conn.route.frame_rx.path_cids_blocked += 1;
					let blocked = conn.frame_path(blocked)?;
					conn.received_path_cids_blocked(blocked, next)?;
				}
			}
		}

		let p = &mut self.paths[path];
		let space = &mut p.spaces[SpaceId::Data];
		if space
			.pending_acks
			.packet_received(now, number, ack_eliciting, &space.dedup)
		{
			p.timers.set(
				PathTimer::MaxAckDelay,
				now.saturating_add(self.ack_frequency.max_ack_delay),
			);
			p.next_bundled_ack_time = Some(now);
		}

		// Issue stream ID credit due to ACKs of outgoing finish/resets and incoming finish/resets
		// on stopped streams. Incoming finishes/resets on open streams are not handled here as they
		// are only freed, and hence only issue credit, once the application has been notified
		// during a read on the stream.
		let pending = &mut self.spaces.data.pending;
		self.streams.queue_max_stream_id(pending);

		if let Some(reason) = close {
			self.lose(reason.into());
			// Reply with a close of our own, the one packet draining allows (RFC 9000 §10.2.2)
			self.state.start_draining(true);
		}

		// The packet may have abandoned its own path, which then migrates nowhere
		let on_path = remote == self.paths[path].data.remote && same_local(local_ip, R::local(self, path));
		if self.side.remote_may_migrate()
			&& !on_path
			&& !is_probing_packet
			&& number == self.paths[path].spaces[SpaceId::Data].rx_packet
			&& self.paths[path].is_open()
		{
			self.migrate(now, path, remote, local_ip.or(R::local(self, path)));
			// Break linkability, if possible
			self.update_rem_cid(path)?;
			self.paths[path].spin = false;
		}

		Ok(())
	}
}
