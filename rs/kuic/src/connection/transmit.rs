//! Building datagrams: which path sends, what limits it, and the packets each datagram holds.

use std::{cmp, task::Poll};

use tracing::trace;

use super::{
	Conn, bandwidth_probe,
	packet_builder::PacketBuilder,
	paths::Path,
	populate::{MIN_ACKS_ALONE_SPACE, SentFrames},
	route::{Paths, Route},
	spaces::SendableFrames,
	state::Phase,
	timer::PathTimer,
};
use crate::{
	Duration, Instant, MAX_CID_SIZE, MAX_TRANSMIT_SIZE, MIN_INITIAL_SIZE, TIMER_GRANULARITY, Transmit,
	TransportErrorCode, VarInt,
	coding::BufMutExt,
	frame::{self, FrameStruct},
	packet::{PacketNumber, SpaceId},
	shared::EcnCodepoint,
};

/// What the congestion controller held data back on
#[derive(Debug, Clone, Copy)]
pub(super) enum CongestionLimit {
	/// The congestion window had no room for another datagram
	Window,
	/// The pacer holds the next send until then
	Pacing { until: Instant },
}

/// Minimal remaining size to allow packet coalescing, excluding cryptographic tag
///
/// This must be at least as large as the header for a well-formed empty packet to be coalesced,
/// plus some space for frames. We only care about handshake headers because short header packets
/// necessarily have smaller headers, and initial packets are only ever the first packet in a
/// datagram (because we coalesce in ascending packet space order and the only reason to split a
/// packet is when packet space changes).
const MIN_PACKET_SPACE: usize = MAX_HANDSHAKE_HEADER_SIZE + 32;

/// [`MIN_PACKET_SPACE`] for a 1-RTT packet starting its own datagram, whose short header leaves
/// the same room for frames
///
/// An unvalidated path's datagram may be this small, as one answering a migrated peer's PING.
const MIN_SHORT_PACKET_SPACE: usize = 1 + MAX_CID_SIZE + 4 + 32;

/// The least room a packet in `space` needs, excluding its tag
fn min_packet_space(space: SpaceId) -> usize {
	match space {
		SpaceId::Data => MIN_SHORT_PACKET_SPACE,
		SpaceId::Initial | SpaceId::Handshake => MIN_PACKET_SPACE,
	}
}

/// Largest amount of space that could be occupied by a Handshake packet's header
///
/// Excludes packet-type-specific fields such as packet number or Initial token
// https://www.rfc-editor.org/rfc/rfc9000.html#name-handshake-packet: flags + version + dcid len + dcid +
// scid len + scid + length + pn
const MAX_HANDSHAKE_HEADER_SIZE: usize =
	1 + 4 + 1 + MAX_CID_SIZE + 1 + MAX_CID_SIZE + VarInt::from_u32(u16::MAX as u32).size() + 4;

impl<R: Route> Conn<R> {
	pub fn poll_transmit(
		&mut self,
		waiter: &kio::Waiter,
		now: Instant,
		max_datagrams: usize,
		buf: &mut Vec<u8>,
	) -> Poll<Transmit> {
		match self.transmit(now, max_datagrams, buf) {
			Some((transmit, _)) => Poll::Ready(transmit),
			None => {
				self.streams.waits.register_transmit(waiter);
				Poll::Pending
			}
		}
	}

	/// The packets to transmit now, if any, as [`Self::poll_transmit`] without the wait, with the
	/// local end of the path they leave from, which the driver maps to a socket and an interface
	#[must_use]
	pub(crate) fn transmit(
		&mut self,
		now: Instant,
		max_datagrams: usize,
		buf: &mut Vec<u8>,
	) -> Option<(Transmit, Option<crate::path::Local>)> {
		assert!(max_datagrams != 0);
		// A write that blocked on the peer's credit, or the congestion controller, woke this call:
		// date its wait from here.
		let send_window_full = self.streams.prepare_transmit(now, self.state.is_closed());
		self.observe_waits(now);
		self.forget_retired_new_cids();
		if let Some(conn) = R::many(self) {
			conn.drop_stale_frames();
		}
		let data = R::data_path(self);
		// The other paths go first while one may owe frames of its own.
		if self.paths.len() == 1 || !R::others_may_owe(self) {
			debug_assert!(
				self.owing_path(data, None).is_none(),
				"a path owes frames nothing flagged"
			);
			// If the last usable path was abandoned, data may be waiting for a CID.
			if data != R::ZERO && !self.sends_on(data) {
				return None;
			}
			let transmit = self.transmit_data(now, data, max_datagrams, buf, send_window_full)?;
			return Some((transmit, R::local_handle(self, data)));
		}
		self.transmit_paths(now, data, max_datagrams, buf, send_window_full)
	}

	/// Path 0 starts with a handshake CID. Other paths wait for both confirmation and a
	/// destination CID. Abandoned paths acknowledge late packets over the data path.
	pub(super) fn sends_on(&self, path: R::Path) -> bool {
		self.paths.get(path).is_some_and(Path::is_open)
			&& (path == R::ZERO
				|| (self.spaces[SpaceId::Handshake].crypto.is_none()
					&& self.cids.get(path).is_some_and(|cids| cids.remote.is_some())))
	}

	/// [`Self::transmit`] on a connection holding several paths, out of line, so a connection on
	/// one path pays nothing for it
	///
	/// The paths that carry no data send only their own frames, such as a challenge or a probe, so
	/// they go first and the data path cannot starve them. Each keeps its own pacing deadline,
	/// which [`Self::poll_timeout`] takes the earliest of.
	#[cold]
	#[inline(never)]
	fn transmit_paths(
		&mut self,
		now: Instant,
		data: R::Path,
		max_datagrams: usize,
		buf: &mut Vec<u8>,
		send_window_full: bool,
	) -> Option<(Transmit, Option<crate::path::Local>)> {
		// Each path's pacer keeps its own deadline, so the order they send in moves none
		let mut next = self.owing_path(data, None);
		if next.is_none()
			&& let Some(conn) = R::many(self)
		{
			conn.route.others_owe = false;
		}
		while let Some(path) = next {
			if let Some(transmit) = self.transmit_on::<false>(now, path, max_datagrams, buf, send_window_full) {
				return Some((transmit, R::local_handle(self, path)));
			}
			next = self.owing_path(data, Some(path));
		}
		let transmit = match self.sends_on(data) {
			true => self.transmit_data(now, data, max_datagrams, buf, send_window_full),
			false => None,
		};
		Some((transmit?, R::local_handle(self, data)))
	}

	/// [`Self::transmit_on`] for `data`, the path that carries data
	///
	/// A packet refused at the AEAD's confidentiality limit closes the connection unsent. Its
	/// CONNECTION_CLOSE goes out in the same call, as the caller waits for a wake once told there
	/// is nothing to send.
	fn transmit_data(
		&mut self,
		now: Instant,
		data: R::Path,
		max_datagrams: usize,
		buf: &mut Vec<u8>,
		send_window_full: bool,
	) -> Option<Transmit> {
		let transmit = self.transmit_on::<true>(now, data, max_datagrams, buf, send_window_full);
		if transmit.is_none() && self.state.owes_close() {
			return self.transmit_on::<true>(now, data, max_datagrams, buf, send_window_full);
		}
		transmit
	}

	/// The lowest path above `above`, or of all without it, besides `data`, that may send and owes
	/// frames of its own
	fn owing_path(&self, data: R::Path, above: Option<R::Path>) -> Option<R::Path> {
		self.paths.find(above, |path, p| {
			path != data && p.owes_own_frames() && self.sends_on(path)
		})
	}

	/// Note that `path` may owe frames of its own now, unless it carries data, which sends them
	/// anyway (`ManyState::others_owe`)
	#[inline]
	pub(super) fn may_owe(&mut self, path: R::Path) {
		if let Some(conn) = R::many(self)
			&& R::id(path) != conn.route.data_path
		{
			conn.route.others_owe = true;
		}
	}

	/// The packets to transmit now on `path`, which carries the connection's data,
	/// retransmissions, and closes only when `data` is set: otherwise just its own
	/// acknowledgements, probes, challenges, and responses
	fn transmit_on<const DATA: bool>(
		&mut self,
		now: Instant,
		path: R::Path,
		max_datagrams: usize,
		buf: &mut Vec<u8>,
		send_window_full: bool,
	) -> Option<Transmit> {
		debug_assert!(self.sends_on(path), "{path} may not send");
		let max_datagrams = match self.config.segmentation_offload {
			false => 1,
			true => max_datagrams,
		};
		let data = &self.paths[path].data;
		let mtu = data.current_mtu();
		// `C.send_quantum` bounds one aggregate scheduled and transmitted together as a unit,
		// which for a GSO batch is its datagram count. Controllers that don't compute one leave
		// the batch bounded only by what the caller offered.
		// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-06.html#section-5.6.3>
		let max_datagrams = match data.congestion.burst() {
			Some(send_quantum) => {
				let datagrams = send_quantum / u64::from(mtu);
				max_datagrams.min(usize::try_from(datagrams).unwrap_or(usize::MAX).max(1))
			}
			None => max_datagrams,
		};
		// Rechecked per call since MTU discovery can grow the segments. A lone datagram above the
		// limit is left to the socket: only an IPv6 path configured past it can carry one.
		let max_datagrams = max_datagrams.min((MAX_TRANSMIT_SIZE / usize::from(mtu)).max(1));

		let mut num_datagrams = 0;
		// Position in `buf` of the first byte of the current UDP datagram. When coalescing QUIC
		// packets, this can be earlier than the start of the current QUIC packet.
		let mut datagram_start = 0;
		let mut segment_size = usize::from(mtu);
		// No datagram may outgrow what the anti-amplification limit has left (RFC 9000 §8.1). A
		// smaller one still goes out, so a path MTU past the whole budget cannot stall the
		// handshake.
		if let Some(budget) = data.anti_amplification_budget() {
			segment_size = segment_size.min(usize::try_from(budget).unwrap_or(usize::MAX));
		}
		// The peer's maximum UDP payload size can reduce the path MTU below our configured minimum.
		let min_mtu = Ord::min(self.config.min_mtu, mtu);

		// A closing endpoint sends only CONNECTION_CLOSE (RFC 9000 §10.2.1), so a challenge the
		// previous path still owes stays unsent. Each is asked for here, inline, before its sender
		// is called, which a route compiling several copies of this function keeps out of line.
		let p = &self.paths[path];
		let challenge_due = p
			.prev
			.as_deref()
			.is_some_and(|(_, prev, _)| prev.challenge.is_some_and(|challenge| challenge.pending()));
		let keep_alive_probe_due = p.keep_alive_probe;
		if challenge_due
			&& !self.state.is_closed()
			&& let Some(challenge) = self.send_path_challenge(now, path, buf)
		{
			return Some(challenge);
		}
		if keep_alive_probe_due
			&& !self.state.is_closed()
			&& let Some(probe) = self.send_keep_alive_probe(now, path, buf)
		{
			return Some(probe);
		}
		let dst_cid = self.cids[path].remote.as_ref()?.active();

		// If we need to send a probe, make sure we have something to send.
		let has_handshake = self.paths[path].spaces.has(SpaceId::Initial);
		for space in SpaceId::iter().filter(|&space| has_handshake || space == SpaceId::Data) {
			// Only a probe timeout leaves one to send, which every other call skips
			if self.paths[path].spaces[space].loss_probes == 0 {
				continue;
			}
			if space != SpaceId::Data {
				// The path holds the handshake's spaces only while the connection does
				if let Some(packets) = self.spaces.get_mut(space) {
					let pending = &mut packets.pending;
					self.paths[path].spaces[space].maybe_queue_probe(pending, false, false, DATA, &mut self.streams);
				}
				continue;
			}

			let room = self.room_1rtt(path, dst_cid.len(), Ord::min(segment_size, usize::from(min_mtu)));
			let has_ack_eliciting_data = self.can_send_1rtt::<DATA>(&self.paths[path], room);
			let request_immediate_ack = self.peer_supports_ack_frequency();

			let pending = &mut self.spaces.data.pending;
			self.paths[path].spaces[space].maybe_queue_probe(
				pending,
				request_immediate_ack,
				has_ack_eliciting_data,
				DATA,
				&mut self.streams,
			);
			// A probe takes its frames from old packets, some maybe for paths gone since, the last
			// path left too, whose packets went out while others were held
			if DATA && let Some(conn) = R::many(self) {
				conn.drop_stale_probe_frames(R::id(path), room);
			}
		}

		// Check whether we need to send a close message
		let close = match *self.state.phase() {
			Phase::Drained => {
				self.paths[path].app_limited = true;
				return None;
			}
			Phase::Draining { send_close } | Phase::Closed { send_close, .. } => {
				// `send_close` is only reset once the associated packet had been
				// encoded successfully. The close goes on the data path alone.
				if !send_close || !DATA {
					self.paths[path].app_limited = true;
					return None;
				}
				true
			}
			_ => false,
		};

		// A client is `Connected` before the server has its Finished: it may still be queued
		// behind the pacer, or lost. A close that replaces it leaves the server unable to complete
		// its handshake, so it only reads an Initial or Handshake close, which carries no
		// application code (RFC 9000 §10.2.3). So the Handshake packet carries the unacknowledged
		// Finished instead, and the server reads the 1-RTT close behind it.
		// Only path 0 has the Handshake space, and only it sends before the handshake is confirmed.
		let finish_first = close
			&& self.side.is_client()
			&& self.highest_space == SpaceId::Data
			&& self.spaces[SpaceId::Handshake].crypto.is_some()
			&& self.paths[path]
				.spaces
				.get(SpaceId::Handshake)
				.is_some_and(|numbers| self.spaces[SpaceId::Handshake].unacked_crypto(numbers).next().is_some());

		// Reserving capacity can provide more capacity than we asked for. However, we are not
		// allowed to write more than `segment_size`. Therefore the maximum capacity is tracked
		// separately.
		let mut buf_capacity = 0;

		let mut coalesce = true;
		let mut builder_storage: Option<PacketBuilder<R::Path>> = None;
		let mut sent_frames = None;
		let mut pad_datagram = false;
		// Whether the datagram carries the current path's PATH_CHALLENGE
		let mut challenge_datagram = false;
		// Whether the datagram's room was cleared to go in flight: the window held it, or it
		// carries a loss probe or a close. A datagram opened by a bare ACK was not.
		let mut datagram_cleared = false;
		let mut pad_datagram_to_mtu = false;
		// Set when either the congestion window or the pacer held a send back; drives
		// `app_limited`, since neither case means the application ran dry.
		let mut send_blocked = false;
		// Set only when the congestion window itself was full. This is the spec's
		// `C.is_cwnd_limited`, which a pacing delay must not stand in for.
		let mut cwnd_blocked = false;
		// Set once the bandwidth probe sent a duplicate or held one back, which it only does once
		// the application ran dry
		let mut probe_filled = false;
		// Set when the send rate cap held a send back: a local policy, not the path, so the
		// controller hears it as application-limited.
		let mut rate_blocked = false;
		// When the pacer releases data ready to send it held back; a held bandwidth probe
		// resends data already in flight, so it is not one.
		let mut pacing_until = None;

		// Whatever still holds a send back sets the pacing timer again, so one that has since
		// cleared, as when the data it held was reset, wakes nobody
		R::set_pacing(self, path, None);

		// What the many-path route sends on the data path alone: its own frames, and the abandoned
		// paths' acknowledgements. Asked once a packet rather than at every check, as only building
		// a packet sends them.
		let mut route_due = match DATA {
			true => self.route_frames_due(),
			false => SendableFrames::empty(),
		};

		// A delayed ACK can wake the sender with just the data space left. Skip
		// packet sizing and send checks for the spaces this path no longer holds.
		let mut space_idx = if has_handshake { 0 } else { SpaceId::Data as usize };
		let spaces = [SpaceId::Initial, SpaceId::Handshake, SpaceId::Data];
		// This loop will potentially spend multiple iterations in the same `SpaceId`,
		// so we cannot trivially rewrite it to take advantage of `SpaceId::iter()`.
		while space_idx < spaces.len() {
			let space_id = spaces[space_idx];
			// Number of bytes available for frames if this is a 1-RTT packet. We're guaranteed to
			// be able to send an individual frame at least this large in the next 1-RTT
			// packet. This could be generalized to support every space, but it's only needed to
			// handle large fixed-size frames, which only exist in 1-RTT (application datagrams). We
			// don't account for coalesced packets potentially occupying space because frames can
			// always spill into the next datagram.
			let frame_space_1rtt = self.room_1rtt(path, dst_cid.len(), segment_size);

			// Is there data or a close message to send in this space?
			let mut can_send = self.space_can_send::<DATA>(path, space_id, frame_space_1rtt);
			if space_id == SpaceId::Data {
				can_send.acks |= route_due.acks;
				can_send.other |= route_due.other;
				// An endpoint only acknowledging needs evidence that its replies get through (RFC 9000
				// §13.2.4), and a PING riding an ACK saves the datagram the keep-alive timer would send
				if DATA && can_send.acks && !can_send.other && !close && self.wants_proof(now) {
					self.paths[path].spaces[space_id].ping_pending = true;
					self.paths[path].spaces[space_id].immediate_ack_pending |= self.peer_supports_ack_frequency();
					can_send.other = true;
				}
			}
			// The packet still being built isn't in flight yet; assume it gets padded to fill
			// the segment
			let untracked_bytes = if let Some(builder) = &builder_storage {
				buf_capacity - builder.partial_encode.start
			} else {
				0
			} as u64;
			// With nothing else to send, resend in-flight data while the controller probes
			let bandwidth_probe =
				space_id == SpaceId::Data
					&& DATA && can_send.is_empty()
					&& !close && match self.bandwidth_probe_ready(now, path, untracked_bytes, segment_size as u64) {
					bandwidth_probe::Ready::Idle => false,
					bandwidth_probe::Ready::Blocked(until) => {
						if let Some(until) = until {
							R::set_pacing(self, path, Some(until));
						}
						send_blocked = true;
						probe_filled = true;
						false
					}
					bandwidth_probe::Ready::Send => {
						probe_filled = true;
						true
					}
				};
			if (can_send.is_empty() && !bandwidth_probe && (!close || self.spaces[space_id].crypto.is_none()))
				|| (finish_first && space_id == SpaceId::Initial)
			{
				space_idx += 1;
				continue;
			}

			// What the space has besides ACKs is all ack-eliciting, as is a bandwidth probe
			let mut ack_eliciting = can_send.other || bandwidth_probe;
			// ACKs due now go out alone when a limit holds back the data they would ride with:
			// an ACK-only packet is not congestion controlled (RFC 9002 §7), and holding it stalls
			// the peer's own sending. Not while an unvalidated path's challenge waits, though:
			// they would spend the anti-amplification budget it waits on, which a peer sending
			// only small packets refills slowly, so its ACKs wait for the window or the send rate
			// cap with it.
			let p = &self.paths[path];
			let acks_alone = space_id == SpaceId::Data
				&& can_send.acks
				&& (p.data.validated || !p.data.challenge.is_some_and(|challenge| challenge.pending()));
			// Set once a limit held this space's data back and its ACKs went out alone, after
			// which nothing ack-eliciting may follow in this call
			let mut held = false;

			pad_datagram_to_mtu |= space_id == SpaceId::Data && self.config.pad_to_mtu;

			// Can we append more data into the current buffer?
			// It is not safe to assume that `buf.len()` is the end of the data,
			// since the last packet might not have been finished.
			let buf_end = if let Some(builder) = &builder_storage {
				buf.len().max(builder.min_size) + builder.tag_len
			} else {
				buf.len()
			};

			let tag_len = self.spaces[space_id].crypto.as_ref().unwrap().packet.local.tag_len();
			// The least room this packet needs past the buffer's end, excluding its tag
			let mut packet_space = min_packet_space(space_id);
			if !coalesce || buf_capacity - buf_end < MIN_PACKET_SPACE + tag_len {
				// We need to send 1 more datagram and extend the buffer for that.

				// Is 1 more datagram allowed?
				if num_datagrams >= max_datagrams {
					// No more datagrams allowed
					break;
				}

				// Anti-amplification counts `total_sent`, which this method updates only at its
				// end, so the datagrams it already built count too: each is one segment. A
				// client's Initial, and a server's ack-eliciting one, is padded to `min_mtu`
				// (RFC 9000 §14.1); when the budget cannot carry that, a later space may still
				// fit.
				let padded = space_id == SpaceId::Initial && (self.side.is_client() || ack_eliciting);
				let built = (segment_size * num_datagrams) as u64;
				let mut datagram = segment_size.max(packet_space + tag_len);
				if padded
					&& self.paths[path]
						.data
						.anti_amplification_blocked(built + datagram.max(usize::from(min_mtu)) as u64)
				{
					trace!(budget = ?self.paths[path].data.anti_amplification_budget(), "Initial blocked by anti-amplification");
					self.defer_initial_probe();
					space_idx += 1;
					continue;
				}
				if self.paths[path]
					.data
					.anti_amplification_blocked(built + datagram as u64)
				{
					// A budget too small for the worst-case packet may still fit a Handshake probe
					// at this connection's actual sizes. Only a batch's first datagram, whose
					// segment the budget caps, may be one: a later one takes the batch's segment
					// size, which can exceed what is left.
					let owes_probe = num_datagrams == 0
						&& space_id == SpaceId::Handshake
						&& self.paths[path].spaces[SpaceId::Handshake].loss_probes > 0;
					let probe_space = owes_probe.then(|| self.handshake_probe_space());
					match probe_space {
						Some(space)
							if !self.paths[path]
								.data
								.anti_amplification_blocked(built + (space + tag_len) as u64) =>
						{
							packet_space = space;
							datagram = segment_size.max(space + tag_len);
						}
						_ => {
							trace!(budget = ?self.paths[path].data.anti_amplification_budget(), "blocked by anti-amplification");
							break;
						}
					}
				}

				// A split hello or certificate needs every datagram. The controller's
				// startup burst can lose the same tail on every PTO. Spread these datagrams
				// over the initial window (RFC 9002 §§7.2, 7.7), including probes, while
				// still coalescing packets. Keep later spaces behind the held CRYPTO
				// so they cannot fill the queue ahead of the keys needed to read them.
				if space_id != SpaceId::Data && !close && !self.spaces[space_id].pending.crypto.is_empty() {
					// The builder has not recorded the previous datagram of a GSO batch yet.
					if num_datagrams != 0 {
						break;
					}
					let last = p.spaces[SpaceId::Initial]
						.time_of_last_ack_eliciting_packet
						.max(p.spaces[SpaceId::Handshake].time_of_last_ack_eliciting_packet);
					if let Some(last) = last {
						let until = last.saturating_add(p.data.rtt.get() / 10);
						if now < until {
							R::set_pacing(self, path, Some(until));
							send_blocked = true;
							pacing_until = Some(until);
							break;
						}
					}
				}

				// Congestion control and pacing checks
				// Tail loss probes must not be blocked by congestion, or a deadlock could arise.
				// Close packets contain only ACKs and CONNECTION_CLOSE, neither of which is
				// congestion controlled, and must not be blocked either: `ack_eliciting` reflects
				// pending frames that will never be sent once closing, and a closed connection no
				// longer processes ACKs, so the window could never drain
				// (see https://github.com/quinn-rs/quinn/issues/2785)
				// A padded Initial counts in flight even when it carries only an ACK (RFC 9002
				// §2), so the window holds it too, though the pacer lets an ACK out at once.
				// The packet carrying a path's pending PATH_CHALLENGE skips the pacer, as a probe
				// does: one the pacer holds can miss the path's validation timeout. Writing the
				// challenge clears `pending`, so only that one datagram skips it.
				let challenge = space_id == SpaceId::Data
					&& self.paths[path]
						.data
						.challenge
						.is_some_and(|challenge| challenge.pending());
				if (ack_eliciting || padded) && self.paths[path].spaces[space_id].loss_probes == 0 && !close {
					debug_assert!(untracked_bytes <= segment_size as u64);

					// A bandwidth probe held back leaves the sender limited by the probe, as
					// `Ready::Blocked` does, not by the window or the pacer: only data it has to
					// send counts for those.
					let bytes_to_send = segment_size as u64 + untracked_bytes;
					// A sparse frame can be ACKed before a full segment earns credit. Let a
					// target-paced duplicate use positive credit, charging its actual size
					// on transmit. The pacer repays the overshoot before the next packet.
					let pace_bytes =
						if bandwidth_probe && !bandwidth_probe::paces_probe(&mut *self.paths[path].data.congestion) {
							untracked_bytes + 1
						} else {
							bytes_to_send
						};
					if self.paths[path].data.in_flight.bytes + bytes_to_send > self.paths[path].data.congestion.window()
					{
						send_blocked = true;
						cwnd_blocked |= !bandwidth_probe;
						trace!("blocked by congestion control");
						if !acks_alone {
							// We continue instead of breaking here in order to avoid
							// blocking loss probes queued for higher spaces.
							space_idx += 1;
							continue;
						}
						held = true;
					}
					// Check whether the next datagram is blocked by pacing
					else if ack_eliciting
						&& !challenge && let Some(delay) = self.paths[path].data.congestion.pace(now, pace_bytes)
					{
						R::set_pacing(self, path, Some(delay));
						send_blocked = true;
						if !bandwidth_probe {
							pacing_until = Some(delay);
						}
						// Loss probes should be subject to pacing, even though
						// they are not congestion controlled.
						trace!("blocked by pacing");
						if !acks_alone {
							break;
						}
						held = true;
					}
				}

				// Loss probes are held to the send rate cap too: it refills with time, unlike the
				// congestion window, so a probe only waits, and a peer faking loss cannot draw
				// probes past the cap.
				if ack_eliciting
					&& !held && !close
					&& let Some(delay) = self
						.send_rate
						.as_mut()
						.and_then(|cap| cap.delay(now, segment_size as u64 + untracked_bytes))
				{
					R::set_pacing(self, path, Some(delay));
					rate_blocked = true;
					trace!("blocked by the send rate cap");
					if !acks_alone {
						break;
					}
					held = true;
				}
				if held {
					trace!("sending ACKs alone");
					ack_eliciting = false;
				}
				// A datagram of ACKs alone too small for the newest range of one would go out with
				// no frame
				if space_id == SpaceId::Data
					&& !ack_eliciting
					&& !close && segment_size < MIN_ACKS_ALONE_SPACE
					&& !self.acks_fit_alone::<DATA>(now, path, self.room_1rtt(path, dst_cid.len(), segment_size))
				{
					break;
				}

				// Finish current packet
				if let Some(mut builder) = builder_storage.take() {
					if pad_datagram {
						self.pad_datagram(&mut builder, min_mtu, buf_capacity - datagram_start, challenge_datagram);
					}

					if num_datagrams > 1 || pad_datagram_to_mtu {
						// If too many padding bytes would be required to continue the GSO batch
						// after this packet, end the GSO batch here. Ensures that fixed-size frames
						// with heterogeneous sizes (e.g. application datagrams) won't inadvertently
						// waste large amounts of bandwidth. The exact threshold is a bit arbitrary
						// and might benefit from further tuning, though there's no universally
						// optimal value.
						//
						// Additionally, if this datagram is a loss probe and `segment_size` is
						// larger than `min_mtu`, then padding it to `segment_size` to continue
						// the GSO batch would risk failure to recover from a reduction in path
						// MTU. Loss probes are the only packets for which we might grow
						// `buf_capacity` by less than `segment_size`.
						const MAX_PADDING: usize = 16;
						let packet_len_unpadded =
							cmp::max(builder.min_size, buf.len()) - datagram_start + builder.tag_len;
						if (packet_len_unpadded + MAX_PADDING < segment_size && !pad_datagram_to_mtu)
							|| datagram_start + segment_size > buf_capacity
						{
							trace!(
								"GSO truncated by demand for {} padding bytes or loss probe",
								segment_size - packet_len_unpadded
							);
							builder_storage = Some(builder);
							break;
						}

						// Pad the current datagram to GSO segment size so it can be included in the
						// GSO batch.
						builder.pad_to(segment_size as u16);
					}

					builder.finish_and_track(now, self, sent_frames.take(), buf);

					if num_datagrams == 1 {
						// Set the segment size for this GSO batch to the size of the first UDP
						// datagram in the batch. Larger data that cannot be fragmented
						// (e.g. application datagrams) will be included in a future batch. When
						// sending large enough volumes of data for GSO to be useful, we expect
						// packet sizes to usually be consistent, e.g. populated by max-size STREAM
						// frames or uniformly sized datagrams.
						segment_size = buf.len();
						// Clip the unused capacity out of the buffer so future packets don't
						// overrun
						buf_capacity = buf.len();

						// Every later segment is capped at the first one's size. If that is
						// too small to be worth sending, end the batch so the rest goes out
						// at full size.
						if segment_size < MIN_PACKET_SPACE {
							break;
						}

						// Check whether the data we planned to send will fit in the reduced segment
						// size. If not, bail out and leave it for the next GSO batch so we don't
						// end up trying to send an empty packet. We can't easily compute the right
						// segment size before the original call to `space_can_send`, because at
						// that time we haven't determined whether we're going to coalesce with the
						// first datagram or potentially pad it to `min_mtu`.
						// A probe's duplicates split to fit any segment.
						if space_id == SpaceId::Data && !bandwidth_probe {
							// The number the next segment takes, which the iteration peeked too: read
							// again rather than keep that one live across the iteration, where it
							// costs the send loop a spill on every packet
							let frame_space_1rtt = self.room_1rtt(path, dst_cid.len(), segment_size);
							let can_send = self.space_can_send::<DATA>(path, space_id, frame_space_1rtt);
							// What was planned must still fit, or it waits for the next batch at full
							// size rather than leave the segment to ACKs and a PING; ACKs alone, as a
							// limit holding the data back leaves them, must fit their newest range,
							// or they too wait for a batch of their own
							let fits = (!held && (can_send.other || route_due.other))
								|| (!ack_eliciting
									&& (can_send.acks || route_due.acks)
									&& self.acks_fit_alone::<DATA>(now, path, frame_space_1rtt));
							if !fits {
								break;
							}
						}
					}
				}

				// ACKs going alone are no probe, so they leave the probe to a later datagram
				let probe = !held && self.paths[path].spaces[space_id].loss_probes > 0;
				datagram_cleared = ack_eliciting || padded || close || probe;

				// Allocate space for another datagram
				let next_datagram_size_limit = match probe {
					false => segment_size,
					true => {
						self.paths[path].spaces[space_id].loss_probes -= 1;
						// Clamp the datagram to at most the minimum MTU to ensure that loss probes
						// can get through and enable recovery even if the path MTU has shrank
						// unexpectedly.
						cmp::min(segment_size, usize::from(min_mtu))
					}
				};
				buf_capacity += next_datagram_size_limit;
				if buf.capacity() < buf_capacity {
					// We reserve the maximum space for sending `max_datagrams` upfront
					// to avoid any reallocations if more datagrams have to be appended later on.
					// Benchmarks have shown shown a 5-10% throughput improvement
					// compared to continuously resizing the datagram buffer.
					// While this will lead to over-allocation for small transmits
					// (e.g. purely containing ACKs), modern memory allocators
					// (e.g. mimalloc and jemalloc) will pool certain allocation sizes
					// and therefore this is still rather efficient.
					buf.reserve(max_datagrams * segment_size);
				}
				num_datagrams += 1;
				coalesce = true;
				pad_datagram = false;
				challenge_datagram = false;
				datagram_start = buf.len();

				debug_assert_eq!(
					datagram_start % segment_size,
					0,
					"datagrams in a GSO batch must be aligned to the segment size"
				);
			} else {
				// We can append/coalesce the next packet into the current
				// datagram, if the window holds it: one behind a bare ACK was never checked.
				if ack_eliciting
					&& !close && !datagram_cleared
					&& self.paths[path].spaces[space_id].loss_probes == 0
					&& self.paths[path].data.in_flight.bytes + untracked_bytes
						> self.paths[path].data.congestion.window()
				{
					send_blocked = true;
					cwnd_blocked |= !bandwidth_probe;
					trace!("blocked by congestion control");
					if !acks_alone {
						space_idx += 1;
						continue;
					}
					trace!("sending ACKs alone");
					held = true;
					ack_eliciting = false;
				}
				// As above, for a packet coalesced into what room the datagram has left: at least
				// `MIN_PACKET_SPACE` and a tag, which only a key with a tag under 12 bytes leaves too
				// small (every QUIC version 1 AEAD's is 16)
				let room = buf_capacity - buf_end;
				if space_id == SpaceId::Data
					&& !ack_eliciting
					&& !close && room < MIN_ACKS_ALONE_SPACE
					&& !self.acks_fit_alone::<DATA>(now, path, self.room_1rtt(path, dst_cid.len(), room))
				{
					break;
				}
				// Finish current packet without adding extra padding
				if let Some(builder) = builder_storage.take() {
					builder.finish_and_track(now, self, sent_frames.take(), buf);
				}
			}

			debug_assert!(buf_capacity - buf.len() >= packet_space);

			//
			// From here on, we've determined that a packet will definitely be sent.
			//

			if self.spaces[SpaceId::Initial].crypto.is_some() && space_id == SpaceId::Handshake && self.side.is_client()
			{
				// A client stops both sending and processing Initial packets when it
				// sends its first Handshake packet.
				self.discard_space(now, SpaceId::Initial);
			}
			if let Some(prev) = &mut self.prev_crypto {
				prev.update_unacked = false;
			}

			debug_assert!(
				builder_storage.is_none() && sent_frames.is_none(),
				"Previous packet must have been finished"
			);

			let builder = builder_storage.insert(PacketBuilder::new(
				now,
				path,
				space_id,
				dst_cid,
				buf,
				buf_capacity,
				datagram_start,
				ack_eliciting,
				self,
			)?);
			coalesce = coalesce && !builder.short_header;

			// https://tools.ietf.org/html/draft-ietf-quic-transport-34#section-14.1
			pad_datagram |= space_id == SpaceId::Initial && (self.side.is_client() || ack_eliciting);

			if close {
				trace!("sending CONNECTION_CLOSE");
				// Encode ACKs before the ConnectionClose message, to give the receiver
				// a better approximate on what data has been processed. This is
				// especially important with ack delay, since the peer might not
				// have gotten any other ACK for the data earlier on.
				let p = &mut self.paths[path];
				if !p.spaces[space_id].pending_acks.ranges().is_empty() {
					// Reserve room for CONNECTION_CLOSE even when an Initial token leaves
					// little space after the header.
					Self::try_populate_acks(
						now,
						Self::ack_path(path, space_id),
						p.receiving_ecn,
						None,
						&mut SentFrames::default(),
						&mut p.spaces[space_id],
						buf,
						&mut self.stats.frame_tx,
						builder.max_size - frame::ConnectionClose::SIZE_BOUND,
						0,
						false,
					);
				}

				// All or nothing: part of the flight would not complete the handshake. A flight
				// too big for one packet (a large client certificate chain) keeps the plain close.
				// It must also leave room to coalesce the 1-RTT close, or a one-datagram budget
				// resends this packet on every poll and never reaches the close. Both spaces share
				// the negotiated suite, so the 1-RTT tag is as long as this one.
				// Nothing is dequeued, so a close resent for a lost flight carries it again.
				let finished = &self.spaces[space_id];
				let finished_numbers = &self.paths[path].spaces[space_id];
				let carry_finished = finish_first
					&& space_id == SpaceId::Handshake
					&& buf.len()
						+ finished
							.unacked_crypto(finished_numbers)
							.map(|frame| frame::Crypto::SIZE_BOUND + frame.data.len())
							.sum::<usize>() + MIN_PACKET_SPACE
						+ builder.tag_len <= builder.max_size;
				if carry_finished {
					for frame in finished.unacked_crypto(finished_numbers) {
						trace!("CRYPTO: off {} len {}", frame.offset, frame.data.len());
						frame.encode(buf);
						self.stats.frame_tx.crypto += 1;
					}
				} else if buf.len() + frame::ConnectionClose::SIZE_BOUND <= builder.max_size {
					let max_frame_size = builder.max_size - buf.len();
					match self.state.phase() {
						Phase::Closed { reason, .. } => {
							if space_id == SpaceId::Data || reason.is_transport_layer() {
								reason.encode(buf, max_frame_size)
							} else {
								frame::ConnectionClose {
									error_code: TransportErrorCode::APPLICATION_ERROR,
									frame_type: None,
									reason: String::new(),
								}
								.encode(buf, max_frame_size)
							}
						}
						Phase::Draining { .. } => frame::ConnectionClose {
							error_code: TransportErrorCode::NO_ERROR,
							frame_type: None,
							reason: String::new(),
						}
						.encode(buf, max_frame_size),
						_ => unreachable!("tried to make a close packet when the connection wasn't closed"),
					}
				}
				if space_id == self.highest_space {
					// Don't send another close packet
					self.state.close_sent();
					// `CONNECTION_CLOSE` is the final packet
					break;
				} else {
					// Send a close frame in every possible space for robustness, per RFC9000
					// "Immediate Close during the Handshake". Don't bother trying to send anything
					// else.
					space_idx += 1;
					continue;
				}
			}

			// Send an off-path PATH_RESPONSE. Prioritized over on-path data to ensure that path
			// validation can occur while the link is saturated. Not in place of ACKs going alone,
			// as the response counts in flight.
			if space_id == SpaceId::Data
				&& !held && num_datagrams == 1
				&& let current_local_ip = R::local(self, path)
				&& let p = &mut self.paths[path]
				&& !p.responses.is_empty()
				// Padded to the smallest maximum datagram size only as far as that address's
				// anti-amplification limit lets (RFC 9000 section 8.2.2), unless it is the 4-tuple
				// the path left, which validated before
				&& let validated = p
					.prev
					.as_deref()
					.filter(|(_, prev, _)| prev.validated)
					.map(|(_, prev, ip)| (prev.remote, *ip))
				&& let Some((token, remote, local_ip, pad)) =
					p.responses.pop_off_path(p.data.remote, current_local_ip, validated)
			{
				// `unwrap` guaranteed to succeed because `builder_storage` was populated just
				// above.
				let mut builder = builder_storage.take().unwrap();
				trace!("PATH_RESPONSE {:08x} (off-path)", token);
				buf.write(frame::FrameType::PATH_RESPONSE);
				buf.write(token);
				self.stats.frame_tx.path_response += 1;
				builder.pad_to(pad);
				builder.finish_and_track(
					now,
					self,
					Some(SentFrames {
						non_retransmits: true,
						off_path: true,
						..SentFrames::default()
					}),
					buf,
				);
				self.stats.udp_tx.on_sent(1, buf.len());
				return Some(Transmit {
					remote,
					size: buf.len(),
					ecn: None,
					segment_size: None,
					local_ip,
				});
			}

			let payload_start = buf.len();
			let mut sent = self.populate_packet::<DATA>(now, space_id, buf, builder, bandwidth_probe);
			// Whether it elicits an acknowledgement follows what went in, not what was planned,
			// which may not fit the room left or may have gone stale (RFC 9002 section 7)
			if space_id == SpaceId::Data && builder.ack_eliciting && !sent.elicits {
				self.planned_frames_missing(&mut sent, buf, builder);
			}
			debug_assert!(buf.len() <= builder.max_size, "frames overflowed the packet");
			// Padding alone is no packet worth a number: every 1-RTT packet carries a frame
			debug_assert!(
				space_id != SpaceId::Data || buf.len() > payload_start,
				"1-RTT packet {} carried no frame: {can_send:?}",
				builder.exact_number
			);
			// Only building a packet sends them, so they can only have gone
			if DATA && space_id == SpaceId::Data && !route_due.is_empty() {
				route_due = self.route_frames_due();
			}

			// ACK-only packets should only be sent when explicitly allowed. If we write them due to
			// any other reason, there is a bug which leads to one component announcing write
			// readiness while not writing any data. This degrades performance. The condition is
			// only checked if the full MTU is available and when potentially large fixed-size
			// frames aren't queued, so that lack of space in the datagram isn't the reason for just
			// writing ACKs.
			debug_assert!(
				!(sent.is_ack_only(&self.streams)
					&& !can_send.acks
					&& can_send.other
					&& (buf_capacity - builder.datagram_start) == self.paths[path].data.current_mtu() as usize
					&& self.streams.datagram_bytes() == 0),
				"SendableFrames was {can_send:?}, but only ACKs have been written"
			);
			pad_datagram |= sent.requires_padding;
			challenge_datagram |= sent.path_challenge;

			if sent.largest_acked.is_some() {
				self.paths[path].spaces[space_id].pending_acks.acks_sent();
				// The timer and the bundling delay belong to 1-RTT ACKs alone
				if space_id == SpaceId::Data {
					self.paths[path].timers.stop(PathTimer::MaxAckDelay);
					self.paths[path].next_bundled_ack_time =
						Some(now.saturating_add(self.next_bundled_ack_delay(path)));
				}
			}

			// Keep information about the packet around until it gets finalized
			sent_frames = Some(sent);

			// The data a limit held back waits for it to clear, behind the ACKs that went alone
			if held {
				break;
			}

			// Don't increment space_idx.
			// We stay in the current space and check if there is more data to send.
		}

		// Finish the last packet
		if let Some(mut builder) = builder_storage {
			if pad_datagram {
				self.pad_datagram(&mut builder, min_mtu, buf_capacity - datagram_start, challenge_datagram);
			}

			// If this datagram is a loss probe and `segment_size` is larger than `min_mtu`,
			// then padding it to `segment_size` would risk failure to recover from a reduction in
			// path MTU.
			// Loss probes are the only packets for which we might grow `buf_capacity`
			// by less than `segment_size`.
			if pad_datagram_to_mtu && buf_capacity >= datagram_start + segment_size {
				builder.pad_to(segment_size as u16);
			}

			builder.finish_and_track(now, self, sent_frames, buf);

			let p = &mut self.paths[path];
			self.qlog
				.emit_recovery_metrics(p.pto_count, &mut p.data, now, self.orig_dst_cid);
		}

		// Exhausting the packet spaces also catches a partial poll that drains the source.
		// A full local send buffer, including reserved headroom, prevents writes from reaching
		// this queue even when the application has more data.
		let app_limited = rate_blocked || (space_idx == spaces.len() && !send_blocked && !send_window_full);
		let p = &mut self.paths[path];
		p.app_limited = app_limited;
		let data = &mut p.data;
		if app_limited {
			data.congestion.on_app_limited(data.in_flight.bytes, &mut data.delivery);
		} else if probe_filled {
			data.congestion
				.on_probe_filled(data.in_flight.bytes, &mut data.delivery);
		}

		if cwnd_blocked {
			data.congestion.on_cwnd_limited();
		}
		// A full window outranks the pacer: the pacer only matters once the window opens. The
		// check charged a packet still being built a whole segment, so the window is full only if
		// the finished packets left no room for another.
		let limit = match (cwnd_blocked && data.window_full(), pacing_until) {
			(true, _) => Some(CongestionLimit::Window),
			(false, Some(until)) => Some(CongestionLimit::Pacing { until }),
			(false, None) => None,
		};
		p.congestion_wait = limit.map(|limit| (now, limit));

		// Send MTU probe if necessary. Only probe validated paths: probes bypass the
		// anti-amplification check above, and until a migrated path is validated, its budget is
		// needed for PATH_CHALLENGE. One still challenged again after a short challenge has not
		// shown it carries `min_mtu`, let alone more. Whatever held this call's data back holds
		// the probe too. Only the path carrying data probes: a backup stays idle but for its
		// keep-alive, and a path that takes the data starts probing then.
		if DATA
			&& buf.is_empty()
			&& self.state.is_established()
			&& p.data.validated
			&& p.data.challenge.is_none()
			&& !send_blocked
			&& !rate_blocked
			// Rebinding can change DF support on every path. Keep tracking probes already in flight.
			&& self.allow_mtud
			&& let Some(probe_size) = p.data.mtud.poll_transmit(now)
			&& self.mtu_probe_cleared(now, path, probe_size)
		{
			let space_id = SpaceId::Data;
			let buf_capacity = probe_size as usize;
			buf.reserve(buf_capacity);

			let mut builder = PacketBuilder::new(now, path, space_id, dst_cid, buf, buf_capacity, 0, true, self)?;
			let pn = builder.exact_number;

			// We implement MTU probes as ping packets padded up to the probe size
			buf.write(frame::FrameType::PING);
			self.stats.frame_tx.ping += 1;

			// If supported by the peer, we want no delays to the probe's ACK
			if self.peer_supports_ack_frequency() {
				buf.write(frame::FrameType::IMMEDIATE_ACK);
				self.stats.frame_tx.immediate_ack += 1;
			}

			builder.pad_to(probe_size);
			let sent_frames = SentFrames {
				non_retransmits: true,
				..Default::default()
			};
			builder.finish_and_track(now, self, Some(sent_frames), buf);
			let p = &mut self.paths[path];
			p.data.mtud.on_probe_sent(pn, probe_size);
			p.stats.sent_plpmtud_probes += 1;
			num_datagrams = 1;

			trace!(?probe_size, "writing MTUD probe");
		}

		if buf.is_empty() {
			return None;
		}

		trace!("sending {} bytes in {} datagrams", buf.len(), num_datagrams);
		let data = &mut self.paths[path].data;
		data.total_sent = data.total_sent.saturating_add(buf.len() as u64);
		let (remote, sending_ecn) = (data.remote, data.sending_ecn);

		self.stats.udp_tx.on_sent(num_datagrams as u64, buf.len());

		Some(Transmit {
			remote,
			size: buf.len(),
			ecn: if sending_ecn { Some(EcnCodepoint::Ect0) } else { None },
			segment_size: match num_datagrams {
				1 => None,
				_ => Some(segment_size),
			},
			local_ip: R::local(self, path),
		})
	}

	/// Whether an MTU probe of `size` bytes may go now: it is ack-eliciting data like any other,
	/// so the congestion window, the pacer, and the send rate cap hold it back too
	fn mtu_probe_cleared(&mut self, now: Instant, path: R::Path, size: u16) -> bool {
		let size = u64::from(size);
		if self.paths[path].data.in_flight.bytes + size > self.paths[path].data.congestion.window() {
			return false;
		}
		let delay = self.paths[path]
			.data
			.congestion
			.pace(now, size)
			.or_else(|| self.send_rate.as_mut().and_then(|cap| cap.delay(now, size)));
		if let Some(delay) = delay {
			R::set_pacing(self, path, Some(delay));
			return false;
		}
		true
	}

	/// Pad a datagram to `min_mtu`, or to its `room` when the anti-amplification limit shrank it
	/// below that. RFC 9000 §8.2.1 exempts such a datagram from padding, and padding past its end
	/// would run into frames written to fill it; a challenge sent in one is marked short.
	fn pad_datagram(&mut self, builder: &mut PacketBuilder<R::Path>, min_mtu: u16, room: usize, challenge: bool) {
		let path = builder.path;
		let room = u16::try_from(room).unwrap_or(u16::MAX);
		if room < min_mtu
			&& challenge
			&& let Some(challenge) = &mut self.paths[path].data.challenge
		{
			challenge.short = true;
		}
		builder.pad_to(min_mtu.min(room));
	}

	/// Send PATH_CHALLENGE for a previous path if necessary
	fn send_path_challenge(&mut self, now: Instant, path: R::Path, buf: &mut Vec<u8>) -> Option<Transmit> {
		let (prev_cid, prev_path, ip) = self.paths[path].prev.as_deref_mut()?;
		let local_ip = *ip;
		let challenge = prev_path.challenge.as_mut().filter(|challenge| challenge.pending())?;
		challenge.repeat_at = Some(now);
		let token = challenge.token;
		let remote = prev_path.remote;
		debug_assert_eq!(
			self.highest_space,
			SpaceId::Data,
			"PATH_CHALLENGE queued without 1-RTT keys"
		);
		buf.reserve(MIN_INITIAL_SIZE as usize);

		let buf_capacity = buf.capacity();

		// Use the previous CID to avoid linking the new path with the previous path. We
		// don't bother accounting for possible retirement of that prev_cid because this is
		// sent once, immediately after migration, when the CID is known to be valid. Even
		// if a post-migration packet caused the CID to be retired, it's fair to pretend
		// this is sent first.
		let mut builder = PacketBuilder::new(now, path, SpaceId::Data, *prev_cid, buf, buf_capacity, 0, false, self)?;
		trace!("validating previous path with PATH_CHALLENGE {:08x}", token);
		buf.write(frame::FrameType::PATH_CHALLENGE);
		buf.write(token);
		self.stats.frame_tx.path_challenge += 1;

		// An endpoint MUST expand datagrams that contain a PATH_CHALLENGE frame
		// to at least the smallest allowed maximum datagram size of 1200 bytes,
		// unless the anti-amplification limit for the path does not permit
		// sending a datagram of this size
		builder.pad_to(MIN_INITIAL_SIZE);

		builder.finish(self, now, buf);
		self.stats.udp_tx.on_sent(1, buf.len());

		Some(Transmit {
			remote,
			size: buf.len(),
			ecn: None,
			segment_size: None,
			local_ip,
		})
	}

	/// Indicate what types of frames are ready to send for the given space
	///
	/// A path that carries no data (`DATA` unset) has only its own frames to send.
	fn space_can_send<const DATA: bool>(
		&mut self,
		path: R::Path,
		space_id: SpaceId,
		frame_space_1rtt: usize,
	) -> SendableFrames {
		if self.spaces[space_id].crypto.is_none() {
			// No keys available for this space
			return SendableFrames::empty();
		}
		// The path has the space: only path 0 sends while the handshake's keys are kept
		// (`Self::sends_on`)
		let path = &self.paths[path];
		let numbers = &path.spaces[space_id];
		let mut can_send = match (DATA, self.spaces.get_mut(space_id)) {
			// A space with keys is held
			(true, Some(packets)) => packets.can_send(numbers, &self.streams),
			(true, None) => SendableFrames::empty(),
			(false, _) => SendableFrames {
				acks: numbers.pending_acks.can_send(),
				other: numbers.ping_pending || numbers.immediate_ack_pending,
			},
		};
		if space_id == SpaceId::Data && !can_send.other {
			can_send.other = self.can_send_1rtt::<DATA>(path, frame_space_1rtt);
		}
		can_send
	}

	/// What the many-path route has for the data path alone: its own frames, and the abandoned
	/// paths' acknowledgements, as they send nothing more
	#[inline(always)]
	pub(super) fn route_frames_due(&self) -> SendableFrames {
		match R::many_ref(self) {
			Some(conn) => SendableFrames {
				acks: conn.abandoned_acks_due(),
				other: conn.route.pending.due(),
			},
			None => SendableFrames::empty(),
		}
	}

	/// The delay to wait after sending an ACK before bundling the next one.
	///
	/// This delay prevents waste of peer's resources with processing bundled
	/// ACKs unnecessarily frequently.
	///
	/// If we receive an ack-eliciting packet while this delay is still pending,
	/// `next_bundled_ack_time` is reset to `now`, which means this delay will be ignored.
	/// So this delay only matters when we keep sending but stop receiving ack-eliciting
	/// packets for a while.
	///
	/// This should be at least `RTT + peer's max_ack_delay`: since a bundled ACK frame rides
	/// along with an ack-eliciting frame, the packet carrying it is itself ack-eliciting.
	/// We should give the peer enough time to acknowledge it.
	/// Otherwise, we risk bundling another ACK before the peer has even had a chance
	/// to acknowledge the previous one, which is a waste of remote peer's resources.
	fn next_bundled_ack_delay(&self, path: R::Path) -> Duration {
		self.paths[path].data.rtt.get() + self.ack_frequency.peer_max_ack_delay + TIMER_GRANULARITY
	}

	/// Whether we have 1-RTT data to send
	///
	/// See also `self.space(SpaceId::Data).can_send()`
	#[inline]
	pub(super) fn can_send_1rtt<const DATA: bool>(&self, path: &Path<R>, max_size: usize) -> bool {
		(DATA && (self.streams.can_send_frames(max_size) || self.streams.owes_streams_blocked())) || path.probes_due()
	}

	/// Size of non-frame data for a 1-RTT packet naming a `cid_len`-byte connection ID
	///
	/// Quantifies space consumed by the QUIC header and AEAD tag. All other bytes in a packet are
	/// frames. Changes if the length of the remote connection ID changes, which is expected to be
	/// rare. Also changes unpredictably with the encoding of `path`'s next packet number, which
	/// follows its latency and packet loss.
	pub(super) fn predict_1rtt_overhead(&self, path: R::Path, cid_len: usize) -> usize {
		let p = &self.paths[path];
		let numbers = &p.spaces[SpaceId::Data];
		let pn = p.packet_number_filter.peek(numbers);
		// A number too far ahead to encode closes the connection before it is sent
		let pn_len = PacketNumber::new(pn, numbers.largest_acked_packet.unwrap_or(0)).map_or(4, PacketNumber::len);
		self.spaces.data.overhead_1rtt(cid_len, pn_len)
	}
}
