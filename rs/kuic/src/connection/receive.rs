//! Taking datagrams apart: decoding, decrypting, and authenticating each packet, and holding those that arrive before their keys.

use std::{
	collections::VecDeque,
	mem,
	net::{IpAddr, SocketAddr},
};

use bytes::{Bytes, BytesMut};
use tracing::{debug, trace, trace_span};

use super::{
	Conn,
	args::ConnectionSide,
	error::Error,
	handshake::{Missing, Promote, Step},
	keep_alive, packet_crypto,
	paths::{Path, PathState, same_local},
	route::{Paths, Route},
	spaces::{self, NumberSpace, PacketSpace},
	state::{self, Phase},
	timer::Timer,
};
use crate::{
	Instant, TransportError, TransportErrorCode, congestion,
	endpoint::Arrival,
	frame,
	packet::{FixedLengthConnectionIdParser, Header, InitialHeader, LongType, Packet, PartialDecode, SpaceId},
	path::Id as PathId,
	shared::{
		ConnectionEvent, ConnectionEventInner, DatagramConnectionEvent, EcnCodepoint, EndpointEventInner, OtherEvent,
		PathDatagram,
	},
};

/// Maximum number of 1-RTT packets buffered while the handshake completes
const MAX_EARLY_1RTT_PACKETS: usize = 16;

/// Maximum number of packets buffered until the keys of their packet number space are available
const MAX_UNDECRYPTABLE_PACKETS: usize = 4;

/// Recovery and timers run at processing time, but an ACK's round trip ended at receipt,
/// even when the packet had to wait for the client's Finished.
#[derive(Clone, Copy)]
pub(super) struct PacketTime {
	pub(super) now: Instant,
	pub(super) received: Instant,
}

impl PacketTime {
	pub(super) fn live(now: Instant) -> Self {
		Self { now, received: now }
	}
}

/// An authenticated 1-RTT packet received before the handshake completed
pub(super) struct EarlyPacket {
	received: Instant,
	arrival: Option<Arrival>,
	remote: SocketAddr,
	local_ip: Option<IpAddr>,
	ecn: Option<EcnCodepoint>,
	number: u64,
	packet: Packet,
}

/// A packet received before the keys of its packet number space were available
pub(super) struct UndecryptablePacket {
	received: Instant,
	arrival: Option<Arrival>,
	path: PathId,
	remote: SocketAddr,
	local_ip: Option<IpAddr>,
	ecn: Option<EcnCodepoint>,
	packet: PartialDecode,
}

impl<R: Route> Conn<R> {
	/// Handle an event from the endpoint, returning the rest of a datagram whose packet completed
	/// the handshake having negotiated multipath, which the many-path route handles
	pub(crate) fn handle_event(&mut self, event: ConnectionEvent) -> Option<Promote> {
		use ConnectionEventInner::*;
		let promote = match event.0 {
			// The endpoint routes this connection only path 0's datagrams as events of their own
			Datagram(datagram) => self.handle_datagram(R::ZERO, datagram),
			Other(event) => {
				self.handle_other(*event);
				None
			}
		};
		// The datagram may have retired connection IDs, or declared lost a packet carrying them
		self.forget_retired_new_cids();
		promote
	}

	/// Handle a datagram whose first packet named a connection ID of `path`
	pub(super) fn handle_datagram(&mut self, path: R::Path, datagram: DatagramConnectionEvent) -> Option<Promote> {
		let DatagramConnectionEvent {
			now,
			arrival,
			remote,
			local_ip,
			ecn,
			first_decode,
			remaining,
		} = datagram;
		// A datagram read after the idle deadline, as one buffered while this process was stopped,
		// finds the connection already timed out: handling it first would restart the idle timer,
		// and its ACKs would fold the stop into the RTT and so into 3 * PTO.
		if self.timers.is_expired(Timer::Idle, now) {
			self.handle_timeout(now);
			return None;
		}
		// One the endpoint routed before it heard that the path was freed, path 0 included, is
		// dropped
		if self.paths.get(path).is_none() {
			Self::freed_path_datagram(path);
			return None;
		}
		// Its packets may leave it owing acknowledgements, or a response
		self.may_owe(path);
		// If this packet could initiate a migration and we're a client or a server that forbids
		// migration, drop the datagram. This could be relaxed to heuristically permit
		// NAT-rebinding-like migration.
		if remote != self.paths[path].data.remote && !self.side.remote_may_migrate() {
			trace!("discarding packet from unrecognized peer {}", remote);
			return None;
		}

		let was_anti_amplification_blocked = self.paths[path].data.anti_amplification_blocked(1);

		// The whole datagram counts here once, whichever route reads the packets it coalesces
		self.stats.udp_rx.datagrams += 1;
		self.stats.udp_rx.bytes += (first_decode.len() + remaining.as_ref().map_or(0, |rest| rest.len())) as u64;
		let data_len = first_decode.len();

		// Coalesced packets share the datagram's arrival
		self.arrival = arrival;
		let step = self.handle_decode(now, path, remote, local_ip, ecn, first_decode);
		// The path's current 4-tuple might have changed inside `handle_decode`, since the packet
		// could have triggered a migration. Make sure the data received is accounted for the most
		// recent one by reading it after `handle_decode`. A datagram from any other address, which
		// was dropped or answered there, raises no path's anti-amplification limit (RFC 9000
		// section 8.1). A validated path has no limit, and never will again, so it counts without
		// asking where the datagram came from.
		let data = &self.paths[path].data;
		let credited = data.validated || (data.remote == remote && same_local(local_ip, R::local(self, path)));
		if credited {
			let data = &mut self.paths[path].data;
			data.total_recvd = data.total_recvd.saturating_add(data_len as u64);
		}

		let rest = match step {
			Step::Promote => Some(remaining),
			Step::Next => {
				remaining.and_then(|data| self.handle_coalesced(now, path, remote, local_ip, ecn, data, credited))
			}
		};
		self.arrival = None;
		if let Some(rest) = rest {
			return Some(Promote {
				now,
				arrival,
				remote,
				local_ip,
				ecn,
				rest,
				was_anti_amplification_blocked,
			});
		}
		self.end_datagram(now, path, was_anti_amplification_blocked);
		None
	}

	#[cold]
	#[inline(never)]
	fn freed_path_datagram(path: R::Path) {
		trace!(%path, "discarding packet on a path no longer held");
	}

	/// The accounting after a datagram's packets, received on `path`
	pub(super) fn end_datagram(&mut self, now: Instant, path: R::Path, was_anti_amplification_blocked: bool) {
		let p = &mut self.paths[path];
		self.qlog
			.emit_recovery_metrics(p.pto_count, &mut p.data, now, self.orig_dst_cid);

		if was_anti_amplification_blocked {
			// A prior attempt to set the loss detection timer may have failed due to
			// anti-amplification, so ensure it's set now. Prevents a handshake deadlock if the
			// server's first flight is lost.
			self.set_loss_detection_timer(now, path);
		}
		self.observe_waits(now);
	}

	/// Handle an event besides a datagram on path 0, out of line, as it is rare
	#[cold]
	#[inline(never)]
	fn handle_other(&mut self, event: OtherEvent) {
		match event {
			OtherEvent::NewIdentifiers(path, ids, now, asked) => {
				// A closed connection sends no more connection IDs, and needs no timer to retire them
				if self.state.is_closed() {
					return;
				}
				// This connection asks only for those of paths its route holds. The path ID may be
				// spent or abandoned since it asked, when it needs none: the endpoint routes them
				// until it hears the path is retired.
				let Some(path) = R::path(path) else {
					debug_assert!(false, "identifiers for {path:?}, which this connection never asked for");
					return;
				};
				let Some(cids) = self
					.cids
					.get_mut(path)
					.filter(|_| self.paths.get(path).is_none_or(Path::is_open))
				else {
					return;
				};
				cids.local.new_cids(asked, &ids, now);
				ids.into_iter().rev().for_each(|frame| {
					self.spaces.data.pending.new_cids.push(frame);
				});
				// Update Timer::PushNewCid
				if self.timers.get(Timer::PushNewCid).is_none_or(|x| x <= now) {
					self.reset_cid_retirement();
				}
			}
			// A one-path connection issued no connection ID for another path, so the endpoint
			// routes it none of their datagrams
			OtherEvent::PathDatagram(PathDatagram { path, datagram }) => match R::many(self) {
				Some(conn) => conn.handle_path_datagram(path, datagram),
				None => debug_assert!(false, "datagram for {path:?}, which this connection never opened"),
			},
		}
	}

	pub(super) fn on_packet_authenticated(
		&mut self,
		time: PacketTime,
		path: R::Path,
		space_id: SpaceId,
		ecn: Option<EcnCodepoint>,
		packet: Option<u64>,
		spin: bool,
	) {
		let now = time.now;
		// Only a protected packet is the peer's word: anyone on the path can send a Retry or a
		// Version Negotiation packet.
		if packet.is_some() {
			self.liveness.heard = self.liveness.heard.max(now);
			self.paths[path].route.on_heard(now);
			if self.liveness.is_stale()
				&& let Some(interval) = self.stale_interval()
				&& self.liveness.on_heard(now, interval)
			{
				debug!("peer is live again");
				self.streams.waits.wake_stale();
				self.arm_stale();
			}
			// Only a packet on the path itself keeps it from idling out
			if let Some(conn) = R::many(self) {
				conn.reset_path_idle(now, R::id(path));
			}
		}
		let Some(packet) = packet else {
			return;
		};
		self.reset_idle_timeout(now, space_id);
		self.permit_idle_reset = true;
		// ECN counts are kept per packet number space (RFC 9000 section 13.4.1), which a Retry or
		// Version Negotiation packet has none of, and, unprotected, could come from anyone
		self.paths[path].receiving_ecn |= ecn.is_some();
		if let Some(x) = ecn {
			self.paths[path].spaces[space_id].ecn_counters += x;
		}
		if self.side.is_server() && self.spaces[SpaceId::Initial].crypto.is_some() && space_id == SpaceId::Handshake {
			// A server stops sending and processing Initial packets when it receives its first Handshake packet.
			self.discard_space(now, SpaceId::Initial);
		}
		let p = &mut self.paths[path];
		let space = &mut p.spaces[space_id];
		// The ACK Delay field measures from arrival, so event-loop lag isn't folded into the peer's RTT
		space
			.pending_acks
			.insert_one(packet, self.arrival.map_or(time.received, |arrival| arrival.at));
		if space_id == SpaceId::Data
			&& let (Some(log), Some(Arrival { at, report: true })) = (&mut self.receive_timestamps, self.arrival)
		{
			log.received(packet, at, usize::from(p.data.current_mtu()));
		}
		if packet >= space.rx_packet {
			space.rx_packet = packet;
			// Update outgoing spin bit, inverting iff we're the client
			p.spin = self.side.is_client() ^ spin;
		}

		self.qlog.emit_packet_received(packet, space_id, now, self.orig_dst_cid);
	}

	/// Handle the packets coalesced after a datagram's first, returning what follows the one that
	/// completed the handshake having negotiated multipath, which the many-path route handles
	///
	/// `credited` is whether the datagram's bytes count toward the path's anti-amplification
	/// limit: whether it came from the path's address, after any migration its first packet made,
	/// while the path still has a limit.
	#[expect(
		clippy::too_many_arguments,
		reason = "the datagram metadata is passed unchanged to each coalesced packet"
	)]
	pub(super) fn handle_coalesced(
		&mut self,
		now: Instant,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		ecn: Option<EcnCodepoint>,
		data: BytesMut,
		credited: bool,
	) -> Option<Option<BytesMut>> {
		if credited {
			self.paths[path].data.total_recvd = self.paths[path].data.total_recvd.saturating_add(data.len() as u64);
		}
		let mut remaining = Some(data);
		while let Some(data) = remaining {
			match PartialDecode::new(
				data,
				&FixedLengthConnectionIdParser::new(self.cid_len()),
				self.grease_quic_bit,
			) {
				Ok((partial_decode, rest)) => {
					remaining = rest;
					if let Step::Promote = self.handle_decode(now, path, remote, local_ip, ecn, partial_decode) {
						// What follows counts once the new route reads it
						if credited && let Some(tail) = &remaining {
							let data = &mut self.paths[path].data;
							data.total_recvd = data.total_recvd.saturating_sub(tail.len() as u64);
						}
						return Some(remaining);
					}
				}
				Err(e) => {
					trace!("malformed header: {}", e);
					return None;
				}
			}
		}
		None
	}

	fn handle_decode(
		&mut self,
		now: Instant,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		ecn: Option<EcnCodepoint>,
		mut partial_decode: PartialDecode,
	) -> Step {
		// Keep established traffic on the direct path (wire_decode).
		if !self.state.is_handshake() || !self.side.is_client() {
			return self.handle_packet(PacketTime::live(now), path, remote, local_ip, ecn, partial_decode);
		}
		if partial_decode.space().is_some_and(|space| space > self.highest_space) {
			// The ServerHello may be lost instead of delayed, even when the buffer is full.
			if self.highest_space == SpaceId::Initial {
				self.recover_crypto_early(now, path, Missing::Theirs);
			}
			if self.undecryptable.len() < MAX_UNDECRYPTABLE_PACKETS {
				// The limit counts packets, so each holds only its own bytes
				partial_decode.detach();
				self.undecryptable.push(UndecryptablePacket {
					received: now,
					arrival: self.arrival,
					path: R::id(path),
					remote,
					local_ip,
					ecn,
					packet: partial_decode,
				});
			}
			return Step::Next;
		}
		let step = self.handle_packet(PacketTime::live(now), path, remote, local_ip, ecn, partial_decode);
		if matches!(step, Step::Next) && !self.undecryptable.is_empty() {
			return self.replay_undecryptable(now);
		}
		step
	}

	fn handle_packet(
		&mut self,
		time: PacketTime,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		ecn: Option<EcnCodepoint>,
		partial_decode: PartialDecode,
	) -> Step {
		let Some(packet_crypto::UnprotectHeaderResult {
			packet,
			stateless_reset,
		}) = packet_crypto::unprotect_header(partial_decode, &self.spaces, self.path_reset_token(path))
		else {
			return Step::Next;
		};
		let now = time.now;
		self.stats.udp_rx.ios += 1;
		if let Some(packet) = &packet {
			trace!(
				"got {:?} packet ({} bytes) from {} using id {}",
				packet.header.space(),
				packet.payload.len() + packet.header_data.len(),
				remote,
				packet.header.dst_cid(),
			);
		}

		if self.is_handshaking() && remote != self.paths[path].data.remote {
			debug!("discarding packet with unexpected remote during handshake");
			return Step::Next;
		}

		let handshaking = self.state.is_handshake();
		let was_closed = self.state.is_closed();
		if was_closed {
			if self.state.is_draining() {
				// The connection reads nothing more, but the peer's reset ends the draining period early
				if stateless_reset {
					self.drain();
				}
				return Step::Next;
			}
			// A closed connection reads and answers only protected packets (RFC 9000 section 10.2.1):
			// a Retry or a Version Negotiation packet carries no frames, its payload least of all a
			// peer's CONNECTION_CLOSE
			if !stateless_reset && packet.as_ref().is_some_and(|packet| !packet.header.is_protected()) {
				trace!("discarding unprotected packet on a closed connection");
				return Step::Next;
			}
		}

		let decrypted = match packet {
			None => Err(None),
			Some(mut packet) => self
				.decrypt_packet(now, path, &mut packet)
				.map(move |number| (packet, number)),
		};
		let result = match decrypted {
			_ if stateless_reset => {
				debug!("got stateless reset");
				Err(Error::Reset)
			}
			Err(Some(e)) => {
				debug!("illegal packet: {}", e);
				// A closed connection answers only the packets it accepts
				if was_closed {
					return Step::Next;
				}
				Err(e.into())
			}
			Err(None) => {
				debug!("failed to authenticate packet");
				self.authentication_failures += 1;
				let integrity_limit = self.spaces[self.highest_space]
					.crypto
					.as_ref()
					.unwrap()
					.packet
					.local
					.integrity_limit();
				if self.authentication_failures > integrity_limit {
					Err(TransportError::AEAD_LIMIT_REACHED("integrity limit violated").into())
				} else {
					return Step::Next;
				}
			}
			Ok((mut packet, number)) => {
				let span = match number {
					Some(pn) => trace_span!("recv", space = ?packet.header.space(), pn),
					None => trace_span!("recv", space = ?packet.header.space()),
				};
				let _guard = span.enter();

				// Before the packet's number is recorded or the handshake's timeout restarts, as a
				// discarded packet was not processed (RFC 9000 sections 10.1 and 12.3)
				if self.state.is_handshake() && self.is_foreign(&packet.header) {
					return Step::Next;
				}

				let is_duplicate = |n| self.paths[path].spaces[packet.header.space()].dedup.insert(n);
				if number.is_some_and(is_duplicate) {
					debug!("discarding possible duplicate packet");
					return Step::Next;
				} else if self.state.is_handshake() && packet.header.is_short() {
					// A server has 1-RTT keys before the handshake completes, but must not
					// process 1-RTT packets until it does (RFC 9001 section 5.7). A client's
					// first 1-RTT packets, such as a request sent right after its Finished, can
					// overtake the Finished, so keep a few instead of making the client wait for
					// a retransmission.
					if let Some(number) = number
						&& self.early_1rtt.len() < MAX_EARLY_1RTT_PACKETS
					{
						trace!("buffering short packet during handshake");
						// The client sent this after its Finished, which we lack, so it already
						// holds our whole flight
						if self.side.is_server() {
							self.recover_crypto_early(now, path, Missing::Theirs);
						}
						// The limit counts packets, so each holds only its own bytes. Not
						// `Bytes::copy_from_slice`, whose second caller here would move it out of
						// line for every received DATAGRAM frame.
						packet.header_data = packet.header_data.to_vec().into();
						packet.payload = BytesMut::from(&packet.payload[..]);
						self.early_1rtt.push(EarlyPacket {
							received: time.received,
							arrival: self.arrival,
							remote,
							local_ip,
							ecn,
							number,
							packet,
						});
					} else {
						trace!("dropping short packet during handshake");
					}
					return Step::Next;
				} else {
					self.process_authenticated_packet(time, path, remote, local_ip, ecn, number, packet)
				}
			}
		};

		self.finish_packet(now, path, remote, result, was_closed);

		// The handshake completed on this packet, which is authenticated: the one place a
		// connection becomes established
		if handshaking && !self.state.is_handshake() {
			if self.state.is_established() && self.negotiated_multipath() {
				match R::many(self) {
					// The rest waits for the many-path route, so this one never sees a multipath frame
					None => return Step::Promote,
					Some(conn) => conn.start_multipath(now),
				}
			}
			self.replay_early_1rtt(now);
		}
		Step::Next
	}

	/// Whether a handshake packet names another token or source connection ID than the peer's first
	/// ones, and so is discarded: Initial packets can be spoofed, so it doesn't end the connection
	#[cold]
	#[inline(never)]
	fn is_foreign(&self, header: &Header) -> bool {
		let Phase::Handshake(state) = self.state.phase() else {
			return false;
		};
		let src_cid = match header {
			Header::Initial(InitialHeader { src_cid, token, .. }) => {
				// Clients must send the same retry token in every Initial
				if self.side.is_server() && token != &state.expected_token {
					debug!("discarding Initial with invalid retry token");
					return true;
				}
				src_cid
			}
			Header::Long {
				ty: LongType::Handshake,
				src_cid,
				..
			} => src_cid,
			_ => return false,
		};
		// The server's first Initial is what sets the connection ID the rest are held to
		if state.rem_cid_set && *src_cid != self.rem_handshake_cid {
			debug!(
				"discarding packet with mismatched remote CID: {} != {}",
				self.rem_handshake_cid, src_cid
			);
			return true;
		}
		false
	}

	/// Recheck from the front after each packet since a Handshake can unlock an earlier 1-RTT.
	#[cold]
	pub(super) fn replay_undecryptable(&mut self, now: Instant) -> Step {
		while !self.state.is_closed() {
			let Some(index) = self
				.undecryptable
				.iter()
				.position(|early| early.packet.space() <= Some(self.highest_space))
			else {
				break;
			};
			let early = self.undecryptable.remove(index);
			let path = R::path(early.path).expect("the handshake path exists on both routes");
			let arrival = mem::replace(&mut self.arrival, early.arrival);
			let time = PacketTime {
				now,
				received: early.received,
			};
			let step = self.handle_packet(time, path, early.remote, early.local_ip, early.ecn, early.packet);
			self.arrival = arrival;
			if let Step::Promote = step {
				// resume drains the rest after the route changes.
				return Step::Promote;
			}
		}
		if self.state.is_closed() || self.undecryptable.is_empty() {
			self.undecryptable = Vec::new();
		}
		Step::Next
	}

	/// Process the 1-RTT packets that arrived during the handshake, in order, now it is over
	pub(super) fn replay_early_1rtt(&mut self, now: Instant) {
		for early in mem::take(&mut self.early_1rtt) {
			if self.state.is_closed() {
				break;
			}
			let _guard = trace_span!("recv", space = ?SpaceId::Data, pn = early.number).entered();
			trace!("processing short packet buffered during handshake");
			let was_closed = self.state.is_closed();
			// Only path 0 runs during the handshake
			let arrival = mem::replace(&mut self.arrival, early.arrival);
			let result = self.process_authenticated_packet(
				PacketTime {
					now,
					received: early.received,
				},
				R::ZERO,
				early.remote,
				early.local_ip,
				early.ecn,
				Some(early.number),
				early.packet,
			);
			self.arrival = arrival;
			self.finish_packet(now, R::ZERO, early.remote, result, was_closed);
		}
	}

	/// Process a packet that has been decrypted and authenticated
	#[expect(
		clippy::too_many_arguments,
		reason = "the datagram metadata is passed unchanged to authenticated processing"
	)]
	fn process_authenticated_packet(
		&mut self,
		time: PacketTime,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		ecn: Option<EcnCodepoint>,
		number: Option<u64>,
		packet: Packet,
	) -> Result<(), Error> {
		let now = time.now;
		if !self.state.is_closed() {
			let spin = match packet.header {
				Header::Short { spin, .. } => spin,
				_ => false,
			};
			self.on_packet_authenticated(time, path, packet.header.space(), ecn, number, spin);
		}
		let marked = ecn.is_some_and(EcnCodepoint::is_ce) && packet.header.space() == SpaceId::Data;
		let result = self.process_decrypted_packet(time, path, remote, local_ip, number, packet);
		if marked {
			self.on_ce_mark(path);
		}
		// Only a protected packet is the peer's word: anyone on the path can send a Retry or a
		// Version Negotiation packet. One from another address, such as a probe of a new path,
		// says nothing of the active one.
		if number.is_some() && remote == self.paths[path].data.remote {
			let silent = self.state.is_closed() || !self.paths[path].is_open();
			self.paths[path].on_heard(now, silent);
		}
		result
	}

	/// Report a CE mark on a 1-RTT packet of `path` at once, but only while a packet that asked for
	/// an ACK waits for one: no ACK answers a packet that asked for none (RFC 9000 section 13.2.1)
	///
	/// The handshake's spaces acknowledge every packet that asks at once, marked or not. Out of
	/// line, as marks are rare.
	#[cold]
	#[inline(never)]
	fn on_ce_mark(&mut self, path: R::Path) {
		let acks = &mut self.paths[path].spaces[SpaceId::Data].pending_acks;
		if acks.heard_since_sent() {
			acks.set_immediate_ack_required();
		}
	}

	/// Apply the state transitions that follow processing a packet
	#[inline(always)]
	pub(super) fn finish_packet(
		&mut self,
		now: Instant,
		path: R::Path,
		remote: SocketAddr,
		result: Result<(), Error>,
		was_closed: bool,
	) {
		// Almost every packet leaves the connection open, which keeps the rest out of line
		if result.is_err() || self.state.is_closed() {
			self.finish_closing(now, path, remote, result, was_closed);
		}
	}

	pub(super) fn process_decrypted_packet(
		&mut self,
		time: PacketTime,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		number: Option<u64>,
		packet: Packet,
	) -> Result<(), Error> {
		let now = time.now;
		if self.state.is_established() {
			match packet.header.space() {
				SpaceId::Data => self.process_payload(time, path, remote, local_ip, number.unwrap(), packet)?,
				_ if packet.header.has_frames() => self.process_early_payload(time, path, packet)?,
				_ => {
					trace!("discarding unexpected pre-handshake packet");
				}
			}
			return Ok(());
		}
		let Some(state) = self.state.handshake_mut() else {
			return self.process_closed_packet(packet);
		};
		// Whether a server Initial was processed or a Retry accepted. Packets the client discards
		// never count, or a forged Retry would make it ignore the genuine one.
		let processed_server_packet = state.rem_cid_set || self.retry_src_cid.is_some();

		match packet.header {
			Header::Retry { src_cid: rem_cid, .. } => {
				// Only servers send one, and nothing shows it came from the client, so it is discarded
				// as inconsistent with the connection's state (RFC 9000 section 5.2)
				if self.side.is_server() {
					trace!("discarding Retry sent to a server");
					return Ok(());
				}

				if processed_server_packet
                            || packet.payload.len() <= 16 // token + 16 byte tag
                            || !self.crypto.is_valid_retry(
                                self.cids[R::ZERO].remote().active(),
                                &packet.header_data,
                                &packet.payload,
                            )
                            || rem_cid == self.orig_dst_cid
				{
					trace!("discarding invalid Retry");
					// - After the client has received and processed an Initial or Retry
					//   packet from the server, it MUST discard any subsequent Retry
					//   packets that it receives.
					// - A client MUST discard a Retry packet with a zero-length Retry Token
					//   field.
					// - Clients MUST discard Retry packets that have a Retry Integrity Tag
					//   that cannot be validated
					return Ok(());
				}

				trace!("retrying with CID {}", rem_cid);
				let client_hello = state.client_hello.take().unwrap();
				// The server answered, which restarts the handshake's timeout, and so does the
				// Initial that answers it (RFC 9000 section 10.1). A connection takes one Retry.
				self.reset_idle_timeout(now, SpaceId::Initial);
				self.permit_idle_reset = true;
				self.retry_src_cid = Some(rem_cid);
				self.cids[R::ZERO].remote_mut().update_initial_cid(rem_cid);
				self.rem_handshake_cid = rem_cid;

				// Only path 0 runs the handshake
				if let Some(info) = self.paths[R::ZERO].spaces[SpaceId::Initial].sent_packets.remove(0)
					&& let Some(acked) = self.on_packet_acked(path, info, None)
				{
					let acked = [acked];
					let p = &mut self.paths[path];
					let mut event = congestion::Ack::new(now, &acked, p.data.in_flight.bytes, p.data.rtt.get());
					event.app_limited = p.app_limited;
					p.data.delivery.on_ack(&event);
					p.data.congestion.on_ack(event, &mut p.data.delivery);
				};

				self.discard_space(now, SpaceId::Initial); // Make sure we clean up after any retransmitted Initials
				// A Retry comes before any Handshake keys, so the handshake's spaces are still held
				let initial_keys = self.crypto.initial_keys(rem_cid, self.side.side());
				if let Some(initial) = self.spaces.get_mut(SpaceId::Initial) {
					*initial = PacketSpace {
						crypto: Some(initial_keys),
						crypto_offset: client_hello.len() as u64,
						pending: spaces::Retransmits {
							crypto: VecDeque::from([frame::Crypto {
								offset: 0,
								data: client_hello,
							}]),
							..spaces::Retransmits::default()
						},
						..PacketSpace::new()
					};
				}
				// Packet numbers keep counting up past the Retry
				let numbers = &mut self.paths[R::ZERO].spaces[SpaceId::Initial];
				*numbers = NumberSpace {
					next_packet_number: numbers.next_packet_number,
					..NumberSpace::new(now)
				};

				let token_len = packet.payload.len() - 16;
				let ConnectionSide::Client { token, .. } = &mut self.side else {
					unreachable!("we already short-circuited if we're server");
				};
				// Kept past the packet, so it holds only its own bytes
				*token = packet.payload[..token_len].to_vec().into();
				if let Some(state) = self.state.handshake_mut() {
					*state = state::Handshake {
						expected_token: Bytes::new(),
						rem_cid_set: false,
						client_hello: None,
						ack_heard: false,
					};
				}
				Ok(())
			}
			Header::Long {
				ty: LongType::Handshake,
				..
			} => {
				self.on_path_validated(path);

				self.process_early_payload(time, path, packet)?;
				if self.state.is_closed() {
					return Ok(());
				}

				if self.crypto.is_handshaking() {
					trace!("handshake ongoing");
					return Ok(());
				}

				if self.side.is_client() {
					// Client-only because server params were set from the client's Initial
					let params = self.crypto.transport_parameters()?.ok_or_else(|| {
						TransportError::new(
							TransportErrorCode::crypto(0x6d),
							"transport parameters missing".to_owned(),
						)
					})?;

					if let Some(token) = params.stateless_reset_token {
						self.endpoint_events.push_back(EndpointEventInner::ResetToken(
							PathId::ZERO,
							self.paths[path].data.remote,
							token,
						));
					}
					self.handle_peer_params(params)?;
					self.issue_first_cids(now);
				} else {
					// Server-only
					self.spaces.data.pending.handshake_done = true;
					self.discard_space(now, SpaceId::Handshake);
					self.crypto.confirmed();
					self.streams.waits.confirmed();
					trace!("handshake confirmed");
				}

				self.streams.waits.connected();
				self.state.establish();
				self.liveness = keep_alive::Liveness::new(now);
				self.report_address(path);
				// Swap the handshake idle timeout for the negotiated one.
				self.reset_idle_timeout(now, SpaceId::Data);
				self.arm_keep_alive(None);
				trace!("established");
				Ok(())
			}
			Header::Initial(InitialHeader { src_cid: rem_cid, .. }) => {
				if !state.rem_cid_set {
					trace!("switching remote CID to {}", rem_cid);
					self.cids[R::ZERO].remote_mut().update_initial_cid(rem_cid);
					self.rem_handshake_cid = rem_cid;
					self.orig_rem_cid = rem_cid;
					state.rem_cid_set = true;
				}

				let starting_space = self.highest_space;
				self.process_early_payload(time, path, packet)?;

				if self.side.is_server() && starting_space == SpaceId::Initial && self.highest_space != SpaceId::Initial
				{
					let params = self.crypto.transport_parameters()?.ok_or_else(|| {
						TransportError::new(
							TransportErrorCode::crypto(0x6d),
							"transport parameters missing".to_owned(),
						)
					})?;
					self.handle_peer_params(params)?;
					self.issue_first_cids(now);
				}
				Ok(())
			}
			Header::VersionNegotiate { src_cid, .. } => {
				// RFC 9000 6.2: discard once any other packet was processed
				if processed_server_packet {
					return Ok(());
				}
				// It answers our first Initial, whose destination connection ID it echoes as its
				// source (RFC 9000 section 17.2.1)
				if src_cid != self.orig_dst_cid {
					trace!("discarding Version Negotiation packet with mismatched source CID");
					return Ok(());
				}
				// RFC 8999 section 6: ignore an empty list or one with a truncated version
				let (versions, truncated) = packet.payload.as_chunks::<4>();
				if versions.is_empty() || !truncated.is_empty() {
					trace!("discarding Version Negotiation packet with a malformed version list");
					return Ok(());
				}
				if versions.contains(&self.version.wire().to_be_bytes()) {
					return Ok(());
				}
				debug!("remote doesn't support our version");
				Err(Error::VersionMismatch)
			}
			Header::Short { .. } => {
				unreachable!("short packets received during handshake are discarded in handle_packet")
			}
		}
	}

	fn decrypt_packet(
		&mut self,
		now: Instant,
		path: R::Path,
		packet: &mut Packet,
	) -> Result<Option<u64>, Option<TransportError>> {
		let result = packet_crypto::decrypt_packet_body::<R>(
			packet,
			path,
			&self.spaces,
			&self.paths[path].spaces,
			self.key_phase,
			self.prev_crypto.as_ref(),
			self.next_crypto.as_ref(),
			R::phase_start(self, path),
		)?;

		let Some(result) = result else {
			return Ok(None);
		};
		// While the previous keys are kept, where each path began the current phase tells its
		// later packets of the other phase apart from its earlier ones
		if result.current
			&& self.prev_crypto.is_some()
			&& let Some(conn) = R::many(self)
		{
			let p = &mut conn.paths[R::id(path)];
			p.route.phase_start = Some(
				p.route
					.phase_start
					.map_or(result.number, |start| start.min(result.number)),
			);
		}

		if result.outgoing_key_update_acked
			&& let Some(prev) = self.prev_crypto.as_mut()
		{
			prev.end_packet = Some((path, result.number, now));
			self.set_key_discard_timer(packet.header.space());
		}

		if result.incoming_key_update {
			trace!("key update authenticated");
			self.update_keys(Some((path, result.number, now)), true);
			self.set_key_discard_timer(packet.header.space());
		}

		Ok(Some(result.number))
	}
}
