//! Loss recovery: processing acknowledgements, declaring packets lost, and probing on a timeout.

use std::{cmp, collections::VecDeque, mem, ops::RangeBounds};

use tracing::{debug, error, trace};

#[cfg(doc)]
use super::paths::RttEstimator;
use super::{
	Conn,
	ack_frequency::AckFrequencyState,
	handshake::Missing,
	lost_packets,
	paths::{PathData, PathState, Report},
	qlog::QlogSink,
	receive::PacketTime,
	route::{Paths, Route},
	spaces::{self, NumberSpace, SentPacket},
	stats::PathStats,
	streams::StreamsState,
	timer::PathTimer,
};
use crate::{
	Duration, Instant, TIMER_GRANULARITY, TransportError, congestion, frame,
	packet::{PacketNumber, SpaceId},
	path::Id as PathId,
	shared::ConnectionId,
};

/// What loss detection reads and changes, borrowed apart from a connection on either route
///
/// Both routes call one [`detect_lost_packets`] with it, so that body stays in one place out of
/// line: inlined into each route, every helper it calls on the sent and lost history would have a
/// second caller, which LLVM moves out of line for the one-path route too. What a route keeps per
/// lost packet beyond this joins it here.
struct LossContext<'a> {
	now: Instant,
	/// The encryption level whose packets are judged
	space_id: SpaceId,
	/// Whether an ACK prompted detection, which only then judges persistent congestion
	due_to_ack: bool,
	/// How far apart two lost ack-eliciting packets show persistent congestion
	congestion_period: Duration,
	/// How many RTTs after it was sent a packet below the largest acknowledged counts as lost
	time_threshold: f32,
	/// The path the packets were sent on, as the ACK frequency state knows it
	path: PathId,
	space: &'a mut NumberSpace,
	/// The path's current 4-tuple
	data: &'a mut PathData,
	/// The 4-tuple before it, while what it sent may still be in flight
	prev: Option<&'a mut PathData>,
	stats: &'a mut PathStats,
	/// What the connection sends again at this encryption level
	pending: &'a mut spaces::Retransmits,
	streams: &'a mut StreamsState,
	ack_frequency: &'a mut AckFrequencyState,
	qlog: &'a QlogSink,
	orig_dst_cid: ConnectionId,
}

/// Declare lost the packets of `cx.space` that RFC 9002 section 6.1 counts as lost, arming the
/// time threshold for the rest, and answer each loss
///
/// Returns whether the current 4-tuple's MTU discovery found a black hole, after which the
/// datagrams queued over its new MTU are to be dropped.
#[inline(never)]
fn detect_lost_packets(cx: LossContext<'_>) -> bool {
	let LossContext {
		now,
		space_id: pn_space,
		due_to_ack,
		congestion_period,
		time_threshold,
		path,
		space,
		data,
		mut prev,
		stats,
		pending,
		streams,
		ack_frequency,
		qlog,
		orig_dst_cid,
	} = cx;
	let mut lost_packets = Vec::<u64>::new();
	let mut lost_mtu_probes = [None; 2];
	// The previous path's probe too, which stays that path's
	let in_flight_mtu_probes = [
		data.mtud.in_flight_mtu_probe(pn_space),
		prev.as_deref().and_then(|prev| prev.mtud.in_flight_mtu_probe(pn_space)),
	];
	let rtt = data.rtt.conservative();
	let loss_delay = cmp::max(rtt.mul_f32(time_threshold), TIMER_GRANULARITY);

	let largest_acked_packet = space.largest_acked_packet.unwrap();
	let packet_threshold = u64::from(data.reordering);
	let mut size_of_lost_packets = 0u64;

	// InPersistentCongestion: Determine if all packets in the time period before the newest
	// lost packet, including the edges, are marked lost.
	let mut persistent_congestion_start: Option<Instant> = None;
	let mut prev_packet = None;
	let mut in_persistent_congestion = false;
	space.loss_time = None;

	for (packet, info) in space.sent_packets.range(0..largest_acked_packet) {
		if prev_packet != Some(packet.wrapping_sub(1)) {
			// An intervening packet was acknowledged
			persistent_congestion_start = None;
		}

		// Packets sent before now - loss_delay are deemed lost.
		// However, we avoid this subtraction as it can panic and there's no
		// saturating equivalent of this substraction operation with a Duration.
		let packet_too_old = now.saturating_duration_since(info.time_sent) >= loss_delay;
		if packet_too_old || largest_acked_packet >= packet + packet_threshold {
			if let Some(i) = in_flight_mtu_probes.iter().position(|&probe| probe == Some(packet)) {
				// Lost MTU probes are not included in `lost_packets`, because they should not
				// trigger a congestion control response
				lost_mtu_probes[i] = Some(packet);
			} else {
				lost_packets.push(packet);
				size_of_lost_packets += info.size as u64;
				// A packet sent before a swap, its stamp cleared, takes no part: the controller
				// swapped in hears nothing of a blackout that began before it
				if info.ack_eliciting && due_to_ack && info.congestion.is_some() {
					match persistent_congestion_start {
						// Two ACK-eliciting packets lost more than congestion_period apart, with no
						// ACKed packets in between
						Some(start) if info.time_sent.saturating_duration_since(start) > congestion_period => {
							in_persistent_congestion = true;
						}
						// Persistent congestion must start after the first RTT sample
						None if data
							.first_packet_after_rtt_sample
							.is_some_and(|x| x < (pn_space, packet)) =>
						{
							persistent_congestion_start = Some(info.time_sent);
						}
						_ => {}
					}
				}
			}
		} else {
			let next_loss_time = info.time_sent.saturating_add(loss_delay);
			space.loss_time = Some(space.loss_time.map_or(next_loss_time, |x| cmp::min(x, next_loss_time)));
			persistent_congestion_start = None;
		}

		prev_packet = Some(packet);
	}

	// Forget the losses we reasonably think will never arrive late, by `msquic`'s criterion: two
	// probe timeouts after the packet was sent.
	space.lost_packets.expire(now, 2 * data.rtt.pto_base());

	// The 4-tuple a packet was sent on: the previous one if it went there, otherwise the current
	// one
	fn sent_on<'a>(data: &'a mut PathData, prev: Option<&'a mut PathData>, generation: u64) -> &'a mut PathData {
		match prev {
			Some(prev) if prev.generation() == generation => prev,
			_ => data,
		}
	}

	let mut black_hole = false;
	// OnPacketsLost
	if !lost_packets.is_empty() {
		let mut lost = Vec::new();
		stats.lost_packets += lost_packets.len() as u64;
		stats.lost_bytes += size_of_lost_packets;
		trace!("packets lost: {:?}, bytes lost: {}", lost_packets, size_of_lost_packets);

		// A packet from another path carries another controller's state. While the path
		// validates, its controller hears no loss, as it hears no ACK (see `on_packet_acked`):
		// losses alone read as a path that delivers nothing.
		let generation = data.generation();
		let controller = data.challenge.is_none();
		// Older records make room before these, so a detection's own losses are always recorded
		let (prev_window, prev_in_flight) = prev
			.as_deref()
			.map_or((0, 0), |prev| (prev.congestion.window(), prev.in_flight.bytes));
		let window = data.congestion.window().saturating_add(prev_window);
		let in_flight = data.in_flight.bytes.saturating_add(prev_in_flight);
		// Whether a packet may carry a mark that isn't the running controller's
		let since = space.controller_since;
		let prior = |path_generation: u64, packet: u64| path_generation != generation || packet < since;
		let mut prior_forgotten = 0;
		space.lost_packets.make_room(now, window, in_flight, |lost| {
			prior_forgotten += u64::from(lost.ecn && prior(lost.path_generation, lost.number));
		});
		for &packet in &lost_packets {
			let info = space.sent_packets.remove(packet).unwrap(); // safe: lost_packets is populated just above
			let state = info
				.congestion
				.filter(|_| controller && info.path_generation == generation);
			if let Some(state) = state {
				lost.push(congestion::Lost::new(info.time_sent, info.size, state));
			}
			qlog.emit_packet_lost(packet, &info, loss_delay, pn_space, now, orig_dst_cid);

			// Visit the 4-tuples from newest to oldest to find the one `packet` was sent on
			if !data.remove_in_flight(&info)
				&& let Some(prev) = prev.as_deref_mut()
			{
				prev.remove_in_flight(&info);
			}
			// A probe's duplicates leave the loss of their data to the originals
			if !info.bandwidth_probe {
				for frame in info.stream_frames {
					streams.retransmit(frame);
				}
			}
			let tuple = sent_on(data, prev.as_deref_mut(), info.path_generation);
			if pn_space == SpaceId::Data {
				ack_frequency.on_lost(path, packet);
				if let Report::Sent { sequence, packet: sent } = tuple.report
					&& sent == packet
				{
					tuple.report = Report::Pending(sequence);
				}
			}
			pending.requeue(info.retransmits, streams);
			// Judged against the ACKs of the path that sent it, which `on_ack` feeds the same way
			tuple.mtud.on_non_probe_lost(pn_space, packet, info.size);

			// A packet that never counted in flight, such as one of ACKs alone, has no loss to answer
			if info.size != 0 {
				space.lost_packets.insert(lost_packets::LostPacket {
					number: packet,
					time_sent: info.time_sent,
					path_generation: info.path_generation,
					size: info.size,
					ecn: info.ecn,
					answered: state.is_some(),
				});
			} else {
				prior_forgotten += u64::from(info.ecn && prior(info.path_generation, packet));
			}
		}
		space.ecn_prior_forgotten += prior_forgotten;

		if data.mtud.black_hole_detected(now) {
			stats.black_holes_detected += 1;
			data.congestion.on_mtu_update(data.mtud.current_mtu());
			black_hole = true;
		}
		// The previous path's losses close their burst there, and judge only its own MTU
		if let Some(prev) = prev.as_deref_mut()
			&& prev.mtud.black_hole_detected(now)
		{
			stats.black_holes_detected += 1;
			prev.congestion.on_mtu_update(prev.mtud.current_mtu());
		}

		// Don't apply congestion penalty for lost ack-only packets
		if !lost.is_empty() {
			stats.congestion_events += 1;
			let mut event = congestion::Loss::new(now, &lost, data.in_flight.bytes);
			event.persistent = in_persistent_congestion;
			data.delivery.on_loss(&event);
			data.congestion.on_loss(event, &data.delivery);
		}
	}

	// Handle a lost MTU probe, which only the Data space carries
	for packet in lost_mtu_probes.into_iter().flatten() {
		let info = space.sent_packets.remove(packet).unwrap(); // safe: lost_mtu_probes is omitted from lost_packets, and therefore must not have been removed yet
		if !data.remove_in_flight(&info)
			&& let Some(prev) = prev.as_deref_mut()
		{
			prev.remove_in_flight(&info);
		}
		sent_on(data, prev.as_deref_mut(), info.path_generation)
			.mtud
			.on_probe_lost();
		stats.lost_plpmtud_probes += 1;
	}
	black_hole
}

// Prevents overflow and improves behavior in extreme circumstances
const MAX_BACKOFF_EXPONENT: u32 = 16;

/// The most an established connection's probe timeout backs off, 2^this times its base
///
/// RFC 9002 §6.2.1 doubles it without bound, but nothing arrives during an outage, so only a
/// probe finds a path that came back: unbounded, a 5 s outage leaves the path unused for about
/// 2 s after its return, which costs a trunk under a short playout delay. Persistent congestion
/// still collapses the window, and the idle timeout still closes a path that stays dead. A probe
/// timeout at the cap sends a keep-alive's bare PING rather than data.
const MAX_DATA_BACKOFF_EXPONENT: u32 = 2;

/// The most bare PING probes, keep-alive or past the PTO backoff cap, kept in the sent history:
/// only the latest 32 of a path's, however many an outage sends, so about 1.5 KB past the
/// congestion window from a peer that keeps talking without acknowledging
pub(super) const MAX_TRACKED_PROBES: usize = 32;

impl<R: Route> Conn<R> {
	pub(super) fn on_ack_received(
		&mut self,
		time: PacketTime,
		path: R::Path,
		space: SpaceId,
		ack: frame::Ack,
	) -> Result<(), TransportError> {
		let now = time.now;
		// An ACK of a path this end holds nothing for, path 0's included, is late, and ignored
		// (RFC 10069 section 4); one of a path not opened yet acknowledges nothing it sent, which
		// the check below refuses as for any unsent packet
		let Some(p) = self.paths.get(path) else {
			if R::many_ref(self).is_some_and(|conn| conn.is_retired(R::id(path))) {
				return Ok(());
			}
			return Err(TransportError::PROTOCOL_VIOLATION("unsent packet acked"));
		};
		if ack.largest >= p.spaces[space].next_packet_number {
			return Err(TransportError::PROTOCOL_VIOLATION("unsent packet acked"));
		}
		// A late ACK of an abandoned path credits what it acknowledges, but the path has no loss
		// to detect, as what it had in flight went again elsewhere, nor a controller to feed
		let open = p.is_open();
		// Receive times by packet number, in microseconds since the peer's basis, as we advertise
		// no exponent
		let mut received = Vec::new();
		if let Some(timestamps) = ack.receive_timestamps() {
			let max = self.config.receive_timestamps.map_or(0, |max| max.get() as usize);
			received.extend(timestamps.take(max + 1));
			if received.len() > max {
				return Err(TransportError::PROTOCOL_VIOLATION("too many receive timestamps"));
			}
			received.sort_unstable_by_key(|&(packet, _)| packet);
		}

		// Whether the largest acknowledged packet is new, and whether we still know when it was
		// sent. A forgotten ACK-only packet, or one declared lost, has no send time, so it yields
		// no RTT sample, nor does one sent to an address the peer left (RFC 9000 section 9.4).
		let largest_before = self.paths[path].spaces[space].largest_acked_packet;
		let generation = self.paths[path].data.generation();
		let (new_largest, largest_tracked, largest_on_path) = {
			let space = &mut self.paths[path].spaces[space];
			if space.largest_acked_packet.is_none_or(|pn| ack.largest > pn) {
				space.largest_acked_packet = Some(ack.largest);
				let info = space.sent_packets.get(ack.largest);
				if let Some(info) = info {
					space.largest_acked_packet_sent = info.time_sent;
				}
				let on_path = info.is_some_and(|info| info.path_generation == generation);
				(true, info.is_some(), on_path)
			} else {
				(false, false, false)
			}
		};

		let p = &mut self.paths[path];
		if open && p.spurious_loss(&ack, space, largest_before) {
			kio::sim_sometimes!("a loss proves spurious");
			p.stats.spurious_congestion_events += 1;
			p.data.congestion.on_spurious_loss();
		}

		// Whether it first shows the peer validated the path, which may take over from those that
		// idled out once the ACK is handled. Checked against the ranges, not what is newly
		// acknowledged, so a late ACK of a response declared lost still counts.
		let response_heard =
			space == SpaceId::Data && R::many(self).is_some_and(|conn| conn.responses_acked(R::id(path), &ack));

		let p = &self.paths[path];
		let mut newly_acked = crate::range_set::ArrayRangeSet::new();
		p.spaces[space].newly_acked(&p.packet_number_filter, space, &ack, &mut newly_acked)?;

		if newly_acked.is_empty() {
			let numbers = &mut self.paths[path].spaces[space];
			if numbers.ecn_prior_forgotten != 0 {
				numbers.on_forgotten_marks(ack.ecn);
			}
			if response_heard && let Some(conn) = R::many(self) {
				conn.on_response_heard(now, R::id(path));
			}
			// An ACK of only forgotten keep-alive probes still raises the largest acknowledged, which
			// can reveal a loss: when `soft` is short against the round trip, probes roll out of the
			// sent history before their ACKs return, while each new one pushes the PTO back.
			if new_largest && open {
				self.detect_lost_packets(now, path, space, true);
				// It still shows the peer heard the path, as any ACK of something new does (RFC 9002
				// §6.2.1). The one-path route keeps its backoff, which would move its bytes.
				if space == SpaceId::Data
					&& let Some(conn) = R::many(self)
				{
					conn.on_forgotten_acked(now, R::id(path));
				}
				if space == SpaceId::Data && self.paths[path].forgot_probe(ack.largest) {
					self.on_ack_progress(now, path, now);
				}
				self.set_loss_detection_timer(now, path);
			}
			if open {
				self.check_ack_frequency(path);
			}
			return Ok(());
		}

		let mut ack_eliciting_acked = false;
		// Newly acknowledged packets sent marked, which the peer's ECN counts cover, on this path and
		// on an earlier one
		let mut ecn_acked = 0;
		let mut ecn_acked_prior = 0;
		let mut acked = mem::take(&mut self.acked);
		acked.clear();
		// This end's PATH_ABANDONs the peer now holds, whose path IDs may return their credit
		let mut abandons_heard = tinyvec::TinyVec::<[PathId; 2]>::new();
		for packet in newly_acked.elts() {
			// Only 1-RTT packets carry them, numbered apart from the handshake's
			if space == SpaceId::Data
				&& let Some(frames) = self.paths[path].route.take_sent(packet)
			{
				abandons_heard.extend(frames.abandon.iter().map(|&(path, _)| path));
			}
			if let Some(info) = self.paths[path].spaces[space].sent_packets.remove(packet) {
				if let Some(acked) = info.largest_acked {
					if let Some(state) = self.state.handshake_mut() {
						state.ack_heard |= space == SpaceId::Handshake;
					}
					// Assume ACKs for all packets below the largest acknowledged in `packet` have
					// been received. This can cause the peer to spuriously retransmit if some of
					// our earlier ACKs were lost, but allows for simpler state tracking. See
					// discussion at
					// https://www.rfc-editor.org/rfc/rfc9000.html#name-limiting-ranges-by-tracking
					self.paths[path].spaces[space].pending_acks.subtract_below(acked);
				}
				ack_eliciting_acked |= info.ack_eliciting;
				let this_path = info.path_generation == self.paths[path].data.generation();
				ecn_acked += u64::from(info.ecn && this_path);
				let numbers = &mut self.paths[path].spaces[space];
				// One an earlier path or controller sent may carry a mark that isn't this one's
				if info.ecn && (!this_path || packet < numbers.controller_since) {
					ecn_acked_prior += u64::from(!this_path);
					numbers.on_prior_path_acked(ack.ecn);
				}

				// Notify MTU discovery that a packet was acked, because it might be an MTU probe. One
				// the peer's previous path sent stays that path's, which it may return to.
				let data = self.paths[path].sent_data(info.path_generation);
				if data.mtud.on_acked(space, packet, info.size) {
					data.congestion.on_mtu_update(data.mtud.current_mtu());
				}

				// Packet numbers repeat across spaces, and only 1-RTT packets carry ACK_FREQUENCY. A
				// probe may have taken the packet's retransmits, so its own frames go unrecorded.
				if space == SpaceId::Data {
					self.ack_frequency.on_acked(R::id(path), packet);
				}

				let received = received
					.binary_search_by_key(&packet, |&(packet, _)| packet)
					.ok()
					.map(|i| Duration::from_micros(received[i].1));
				acked.extend(self.on_packet_acked(path, info, received));
			}
		}
		self.streams.end_ack_batch();

		if largest_on_path && ack_eliciting_acked {
			let ack_delay = match space {
				SpaceId::Data => Duration::from_micros(ack.delay_micros(self.peer_params.ack_delay_exponent.0)),
				_ => Duration::ZERO,
			};
			// An ACK answering a probe timeout, whose peer held the largest past one, spans that
			// holding or the loss of its earlier ACKs, as in an outage both ways, rather than the path:
			// the capped delay would leave nearly all of it in. Queueing delays the ACK, not the report.
			if self.paths[path].pto_count == 0 || ack_delay <= self.pto(path, space) {
				let ack_delay = cmp::min(self.ack_frequency.peer_max_ack_delay, ack_delay);
				let p = &mut self.paths[path];
				let rtt = time
					.received
					.saturating_duration_since(p.spaces[space].largest_acked_packet_sent);
				// Share the smoothed estimator's ACK-delay correction, even on sparse paths.
				let adjusted = p.data.rtt.update(ack_delay, rtt);
				p.data.rtt_window.observe(now, adjusted);
				if p.data.first_packet_after_rtt_sample.is_none() {
					p.data.first_packet_after_rtt_sample = Some((space, p.spaces[space].next_packet_number));
				}
			}
		}

		// Must be called before crypto/pto_count are clobbered. The losses this ACK reveals reach
		// the controller before the ACK itself, as RFC 9002's OnAckReceived orders them.
		if open {
			self.detect_lost_packets(now, path, space, true);

			// After the RTT update and loss detection, as RFC 9002's OnAckReceived orders it.
			let p = &mut self.paths[path];
			let mut event = congestion::Ack::new(now, &acked, p.data.in_flight.bytes, p.data.rtt.get());
			event.app_limited = p.app_limited;
			p.data.delivery.on_ack(&event);
			p.data.congestion.on_ack(event, &mut p.data.delivery);
		}
		self.acked = acked;
		let validated = self.peer_completed_address_validation();
		let p = &mut self.paths[path];
		let up = space == SpaceId::Data && p.route.on_acked();
		if validated {
			p.pto_count = 0;
		}
		if up && let Some(conn) = R::many(self) {
			conn.on_path_up(now, R::id(path));
		}
		if response_heard && let Some(conn) = R::many(self) {
			conn.on_response_heard(now, R::id(path));
		}

		if open && space == SpaceId::Data {
			let p = &self.paths[path];
			if ack_eliciting_acked || (new_largest && !largest_tracked && p.forgot_probe(ack.largest)) {
				self.on_ack_progress(now, path, now);
			} else if new_largest && largest_tracked {
				// Nothing makes the peer acknowledge an ACK-only packet promptly, so its ACK proves only
				// that the peer heard us as that left
				self.on_ack_progress(now, path, p.spaces[space].largest_acked_packet_sent);
			}
		}

		// Explicit congestion notification
		let numbers = &mut self.paths[path].spaces[space];
		numbers.ecn_accounted += ecn_acked + ecn_acked_prior;
		if numbers.ecn_prior_forgotten != 0 {
			numbers.on_forgotten_marks(ack.ecn);
		}
		if open && self.paths[path].data.sending_ecn {
			if let Some(ecn) = ack.ecn {
				// We only examine ECN counters from ACKs that we are certain we received in transmit
				// order, allowing us to compute an increase in ECN counts to compare against the number
				// of newly acked packets that remains well-defined in the presence of arbitrary packet
				// reordering.
				if new_largest {
					self.process_ecn(now, path, space, ecn_acked, ecn);
				}
			} else if ecn_acked > 0 {
				// A marked packet acknowledged without counts means the marks went unseen
				// (RFC 9000 §13.4.2.1).
				debug!("ECN not acknowledged by peer");
				self.paths[path].data.sending_ecn = false;
			}
		}

		self.set_loss_detection_timer(now, path);
		if open {
			self.check_ack_frequency(path);
		}
		if !abandons_heard.is_empty()
			&& let Some(conn) = R::many(self)
		{
			for path in abandons_heard {
				conn.path_abandon_heard(now, path);
			}
		}
		Ok(())
	}

	/// Process a new ECN block from an in-order ACK
	fn process_ecn(&mut self, now: Instant, path: R::Path, space: SpaceId, newly_acked: u64, ecn: frame::EcnCounts) {
		let p = &mut self.paths[path];
		let numbers = &mut p.spaces[space];
		match numbers.detect_ecn(newly_acked, ecn) {
			Err(e) => {
				debug!("halting ECN due to verification failure: {}", e);
				p.data.sending_ecn = false;
				// Wipe out the existing value because it might be garbage and could interfere with
				// future attempts to use ECN on new paths.
				numbers.ecn_feedback = frame::EcnCounts::ZERO;
			}
			Ok(false) => {}
			// The marks may be the earlier path's, whose controller this path's never answers for
			Ok(true) if ecn.ce <= numbers.ecn_prior_ce => debug!("CE marks may belong to an earlier path"),
			// While the path validates, its controller hears no congestion signal, as it hears no
			// ACK (see `on_packet_acked`): BBR3 would leave Startup with no bandwidth sample and
			// pace at zero.
			Ok(true) if p.data.challenge.is_some() => {}
			Ok(true) => {
				let sent = numbers.largest_acked_packet_sent;
				p.stats.congestion_events += 1;
				p.data.congestion.on_ce(congestion::Ce::new(now, sent));
			}
		}
	}

	/// Account for `info` being acknowledged, returning what the congestion controller should hear
	/// about it.
	///
	/// Not timing-aware, so it's safe to call this for inferred acks, such as arise from
	/// high-latency handshakes.
	pub(super) fn on_packet_acked(
		&mut self,
		path: R::Path,
		info: SentPacket,
		received: Option<Duration>,
	) -> Option<congestion::Acked> {
		let acked = self.paths[path].on_acked(&info, received);

		// Update state for confirmed delivery of frames
		if let Some(retransmits) = info.retransmits.get() {
			for (&id, &reliable_size) in &retransmits.reset_stream {
				self.streams
					.reset_acked(id, reliable_size, &mut self.spaces.data.pending);
			}
			for frame in &retransmits.stop_sending {
				self.streams.stop_sending_acked(frame.id);
			}
		}

		for frame in info.stream_frames {
			let id = frame.id;
			// A reset held for a peer without RESET_STREAM_AT goes out once it holds the data
			if let Some(reliable_size) = self.streams.received_ack_of(frame, &mut self.spaces.data.pending) {
				self.spaces.data.pending.reset_stream.insert(id, reliable_size);
			}
		}
		acked
	}

	pub(super) fn on_loss_detection_timeout(&mut self, now: Instant, path: R::Path) {
		if let Some((_, pn_space)) = self.loss_time_and_space(path) {
			// Time threshold loss Detection
			self.detect_lost_packets(now, path, pn_space, false);
			self.set_loss_detection_timer(now, path);
			return;
		}

		let Some((due, space)) = self.pto_time_and_space(now, path) else {
			error!("PTO expired while unset");
			return;
		};
		trace!(
			in_flight = self.paths[path].data.in_flight.bytes,
			count = self.paths[path].pto_count,
			?space,
			"PTO fired"
		);
		kio::sim_sometimes!("a probe timeout fires");

		// A PTO with nothing in flight before the peer completed address validation guards
		// against the handshake anti-amplification deadlock; any other is a conventional loss probe
		let count =
			match self.paths[path].data.in_flight.ack_eliciting == 0 && !self.peer_completed_address_validation() {
				true => 1,
				false => 2,
			};
		let p = &mut self.paths[path];
		// At its cap the timeout no longer backs off, so data-bearing probes to a peer that keeps
		// talking without acknowledging would grow the sent history without bound. A bare PING finds
		// a path that came back as fast, and only the latest `MAX_TRACKED_PROBES` stay tracked.
		match space == SpaceId::Data && p.pto_count >= MAX_DATA_BACKOFF_EXPONENT {
			true => p.keep_alive_probe = true,
			false => {
				let numbers = &mut p.spaces[space];
				numbers.loss_probes = numbers.loss_probes.saturating_add(count);
			}
		}
		if space != SpaceId::Data {
			// The whole unacknowledged handshake flight goes in the probe, both spaces coalesced
			// (RFC 9002 §6.2.4), rather than the fired space's oldest packet padded out: a server
			// held to three times what it heard otherwise spends that budget on a padded
			// ServerHello and a Handshake flight apart, and has none left when one is lost again.
			self.requeue_crypto(SpaceId::Initial);
			self.requeue_crypto(SpaceId::Handshake);
			// Initial CRYPTO already declared lost leaves that space nothing in flight to time out,
			// and Handshake packets the peer cannot open yet can fill the window ahead of it, so
			// one of the probes must be its own. Discarding the Initial keys emptied its queue.
			if space == SpaceId::Handshake
				&& !self.spaces[SpaceId::Initial].pending.crypto.is_empty()
				&& let Some((initial, handshake)) = self.paths[path].spaces.handshake_mut()
			{
				initial.loss_probes = initial.loss_probes.saturating_add(1);
				handshake.loss_probes -= count - 1;
			}
		}
		let p = &mut self.paths[path];
		p.probe_when_heard = space == SpaceId::Data
			&& p.spaces[space].time_of_last_ack_eliciting_packet.is_some()
			&& !p.heard_since_sent;
		p.pto_count = p.pto_count.saturating_add(1);
		p.pto_fired = Some(now);
		// The Data space's probe timeouts decide whether the path went silent
		if space == SpaceId::Data
			&& let Some(conn) = R::many(self)
		{
			conn.on_pto(R::id(path), due);
		}
		// After `on_pto`, whose verdict on the first decides what the next one counts from
		self.set_loss_detection_timer(now, path);
	}

	/// Queue an ACK_FREQUENCY frame if `path`'s state has moved the request the peer should hold
	///
	/// Called where that state changes, an ACK, a loss detection timeout, or a new 4-tuple, rather
	/// than on every transmit.
	pub(super) fn check_ack_frequency(&mut self, path: R::Path) {
		// The shared request goes on the data path. A standby path's smaller window
		// must not keep triggering copies of the data path's unchanged request.
		if path == R::data_path(self) && self.highest_space == SpaceId::Data && self.peer_supports_ack_frequency() {
			let pending = &mut self.spaces.data.pending.ack_frequency;
			*pending = self.ack_frequency.should_send_ack_frequency(
				*pending,
				&self.paths[path].data,
				self.config.ack_frequency.as_ref(),
				&self.peer_params,
			);
		}
	}

	/// Act on a peer's packet showing handshake CRYPTO went missing, now rather than at a PTO
	/// (RFC 9002 §6.2.3): re-send ours that it has not acknowledged, or PING in our newest
	/// handshake space for a packet it answers by re-sending its own
	///
	/// A PTO backed off under heavy loss can be seconds out, past a peer's handshake timeout.
	/// At most once a round trip, so the peer's packets that prompted it, such as each datagram
	/// of a lost flight, cannot multiply into a flood; each still crosses the path at most once.
	pub(super) fn recover_crypto_early(&mut self, now: Instant, path: R::Path, missing: Missing) {
		if self
			.early_crypto_sent
			.is_some_and(|sent| now.saturating_duration_since(sent) < self.paths[path].data.rtt.get())
		{
			return;
		}
		let sent = match missing {
			Missing::Ours => {
				let initial = self.requeue_crypto(SpaceId::Initial);
				self.requeue_crypto(SpaceId::Handshake) || initial
			}
			// A client without the ServerHello repeats its ClientHello if unacknowledged: the
			// RFC's server heuristic keys on duplicate Initial CRYPTO, and a server following
			// only that text just ACKs a PING. A server lacking the Finished only PINGs, since
			// the client already holds its whole flight.
			Missing::Theirs => {
				let space = match self.spaces[SpaceId::Handshake].crypto {
					Some(_) => SpaceId::Handshake,
					None => SpaceId::Initial,
				};
				if space == SpaceId::Initial && self.requeue_crypto(space) {
					true
				} else if self.spaces[space].crypto.is_some() {
					// Only path 0 runs the handshake
					self.paths[R::ZERO].spaces[space].ping_pending = true;
					true
				} else {
					false
				}
			}
		};
		if sent {
			kio::sim_sometimes!("lost handshake CRYPTO is recovered before a probe timeout");
			trace!(?missing, "recovering handshake CRYPTO ahead of the PTO");
			self.early_crypto_sent = Some(now);
		}
	}

	/// Move a handshake space's unacknowledged CRYPTO back to pending, reporting whether there was any
	fn requeue_crypto(&mut self, space_id: SpaceId) -> bool {
		let Some(space) = self.spaces.get_mut(space_id).filter(|space| space.crypto.is_some()) else {
			return false;
		};
		let mut recovered = VecDeque::new();
		// Only path 0 runs the handshake
		for packet in self.paths[R::ZERO].spaces[space_id].sent_packets.values_mut(0) {
			if packet.retransmits.get().is_some_and(|x| !x.crypto.is_empty()) {
				recovered.extend(mem::take(&mut packet.retransmits.get_or_create().crypto));
			}
		}
		let any = !recovered.is_empty();
		spaces::queue_crypto(&mut space.pending.crypto, recovered);
		any
	}

	fn detect_lost_packets(&mut self, now: Instant, path: R::Path, pn_space: SpaceId, due_to_ack: bool) {
		// PTO computation must always include max ACK delay, i.e. operate as if in Data space (see
		// RFC9001 §7.6.1).
		let congestion_period = self
			.pto(path, SpaceId::Data)
			.saturating_mul(self.config.persistent_congestion_threshold);
		// Only spaces the path holds have packets to lose, and the path holds the handshake's only
		// while the connection does
		let Some(packets) = self.spaces.get_mut(pn_space) else {
			return;
		};
		let p = &mut self.paths[path];
		let black_hole = detect_lost_packets(LossContext {
			now,
			space_id: pn_space,
			due_to_ack,
			congestion_period,
			time_threshold: self.config.time_threshold,
			path: R::id(path),
			space: &mut p.spaces[pn_space],
			data: &mut p.data,
			prev: p.prev.as_deref_mut().map(|(_, prev, _)| prev),
			stats: &mut p.stats,
			pending: &mut packets.pending,
			streams: &mut self.streams,
			ack_frequency: &mut self.ack_frequency,
			qlog: &self.qlog,
			orig_dst_cid: self.orig_dst_cid,
		});
		if black_hole {
			self.datagrams().drop_oversized();
		}
		// What the many-path route's frames the lost packets carried go again
		if pn_space == SpaceId::Data
			&& let Some(conn) = R::many(self)
		{
			if matches!(conn.paths[R::id(path)].data.report, Report::Pending(_)) {
				conn.may_owe(R::id(path));
			}
			conn.requeue_lost_path_frames(R::id(path));
		}
	}

	fn loss_time_and_space(&self, path: R::Path) -> Option<(Instant, SpaceId)> {
		let spaces = &self.paths[path].spaces;
		// The earliest, and the lowest space of those tied
		let mut earliest: Option<(Instant, SpaceId)> = None;
		let mut consider = |time: Option<Instant>, space| {
			if let Some(time) = time
				&& earliest.is_none_or(|(at, _)| time < at)
			{
				earliest = Some((time, space));
			}
		};
		if let Some((initial, handshake)) = spaces.handshake() {
			consider(initial.loss_time, SpaceId::Initial);
			consider(handshake.loss_time, SpaceId::Handshake);
		}
		consider(spaces.data.loss_time, SpaceId::Data);
		earliest
	}

	fn pto_time_and_space(&self, now: Instant, path: R::Path) -> Option<(Instant, SpaceId)> {
		let p = &self.paths[path];
		let base = p.data.rtt.pto_base();
		// ApplicationData adds max_ack_delay, and backs off no further than its own cap.
		let duration = |space| match space {
			SpaceId::Data => {
				(base + self.ack_frequency.max_ack_delay_for_pto())
					* 2u32.pow(p.pto_count.min(MAX_DATA_BACKOFF_EXPONENT))
			}
			_ => base * 2u32.pow(p.pto_count.min(MAX_BACKOFF_EXPONENT)),
		};

		let spaces = &p.spaces;
		// A client with nothing in flight arms a PTO while the server may be held by its
		// anti-amplification limit (RFC 9002 section 6.2.2.1), which ends once the server
		// validated its address. The path still holds the handshake's spaces until then.
		if p.data.in_flight.ack_eliciting == 0 && !self.peer_completed_address_validation() {
			let space = match self.highest_space {
				SpaceId::Handshake => SpaceId::Handshake,
				_ => SpaceId::Initial,
			};
			if spaces.has(space) {
				return Some((now.saturating_add(duration(space)), space));
			}
		}

		let mut result = None;
		for (space, numbers) in spaces.held() {
			if !numbers.has_in_flight() {
				continue;
			}
			if space == SpaceId::Data {
				// Skip ApplicationData until the handshake is confirmed (RFC 9002 §6.2.1), which
				// discards the Handshake keys: a client's 1-RTT probe before then would back off
				// the PTO that re-sends its Finished.
				if self.is_handshaking() || self.spaces[SpaceId::Handshake].crypto.is_some() {
					return result;
				}
			}
			let Some(mut since) = numbers.time_of_last_ack_eliciting_packet else {
				continue;
			};
			// While another open path could take over, a probe timeout that decides whether the path
			// went silent counts from the oldest packet the peer has not answered, which later sends
			// would otherwise push back. An abandoned path still draining takes over nothing.
			if space == SpaceId::Data
				&& R::many_ref(self).is_some_and(|conn| conn.paths.len() > 1 + usize::from(conn.route.abandoned))
				&& let Some(oldest) = p.route.unacked_since()
			{
				since = since.min(oldest);
			}
			// A fired PTO must always re-arm after the instant it fired. Apply this clamp after
			// the multipath oldest-unanswered adjustment so it cannot be moved back into the past.
			if p.pto_count > 0
				&& let Some(fired) = p.pto_fired
			{
				since = since.max(fired);
			}
			let pto = since.saturating_add(duration(space));
			// A PTO fired at the current instant must re-arm in the future. This is limited to
			// the re-arm path, rather than every loss-detection timer update.
			let pto = if p.pto_fired.is_some() {
				pto.max(now.saturating_add(TIMER_GRANULARITY))
			} else {
				pto
			};
			if result.is_none_or(|(earliest_pto, _)| pto < earliest_pto) {
				result = Some((pto, space));
			}
		}
		result
	}

	pub(super) fn peer_completed_address_validation(&self) -> bool {
		if self.side.is_server() || self.state.is_closed() {
			return true;
		}
		// The server is guaranteed to have validated our address if any of our handshake or 1-RTT
		// packets are acknowledged or we've seen HANDSHAKE_DONE and discarded handshake keys. Only
		// path 0 runs while the client cannot tell yet, and it is abandoned only once it can.
		let Some(numbers) = self.paths.get(R::ZERO).map(|p| &p.spaces) else {
			return true;
		};
		numbers
			.get(SpaceId::Handshake)
			.is_some_and(|space| space.largest_acked_packet.is_some())
			|| numbers[SpaceId::Data].largest_acked_packet.is_some()
			|| (self.spaces.data.crypto.is_some() && self.spaces[SpaceId::Handshake].crypto.is_none())
	}

	/// Moves a loss probe the Initial space owes to the Handshake space, when the
	/// anti-amplification budget cannot carry the padded Initial datagram it needs
	///
	/// A smaller Handshake probe stands in, and as a probe it is not held to the congestion
	/// window. Without it, a server that lost the client's Finished and its ACKs waits for a
	/// client probe that may never come. Only path 0 runs the handshake.
	pub(super) fn defer_initial_probe(&mut self) {
		let Some((initial, handshake)) = self.paths[R::ZERO].spaces.handshake_mut() else {
			return;
		};
		// The path holds the handshake's spaces only while the connection does
		let Some(packets) = self.spaces.get_mut(SpaceId::Handshake) else {
			return;
		};
		if initial.loss_probes == 0 || packets.crypto.is_none() || handshake.loss_probes > 0 {
			return;
		}
		initial.loss_probes -= 1;
		handshake.loss_probes = 1;
		// Probes were queued before this one moved, so it may have nothing to carry yet
		handshake.maybe_queue_probe(&mut packets.pending, false, false, true, &mut self.streams);
	}

	/// The least room a Handshake probe needs at this connection's actual sizes, excluding its
	/// tag: the header and a PING padded for header protection sampling
	pub(super) fn handshake_probe_space(&self) -> usize {
		// Only path 0 runs the handshake
		let numbers = &self.paths[R::ZERO].spaces[SpaceId::Handshake];
		let crypto = self.spaces[SpaceId::Handshake].crypto.as_ref().unwrap();
		// A number too far ahead to encode closes the connection before it is sent
		let pn = PacketNumber::new(numbers.next_packet_number, numbers.largest_acked_packet.unwrap_or(0))
			.map_or(4, PacketNumber::len);
		// flags + version + dcid len + dcid + scid len + scid + length + pn
		let header = 1 + 4 + 1 + self.cids[R::ZERO].remote().active().len() + 1 + self.handshake_cid.len() + 2 + pn;
		let frames = (crypto.header.local.sample_size() + 4)
			.saturating_sub(pn + crypto.packet.local.tag_len())
			.max(1);
		header + frames
	}

	pub(super) fn set_loss_detection_timer(&mut self, now: Instant, path: R::Path) {
		if self.state.is_closed() || !self.paths[path].is_open() {
			// No loss detection takes place on closed connections, or on an abandoned path, whose
			// in-flight data went out again on the others; both stopped the timer already. Ensure
			// we don't restart it inadvertently, e.g. in response to a reordered packet being
			// handled by state-insensitive code.
			return;
		}

		if let Some((loss_time, _)) = self.loss_time_and_space(path) {
			// Time threshold loss detection.
			self.paths[path].timers.set(PathTimer::LossDetection, loss_time);
			return;
		}

		if self.paths[path].data.anti_amplification_blocked(1) {
			// We wouldn't be able to send anything, so don't bother.
			self.paths[path].timers.stop(PathTimer::LossDetection);
			return;
		}

		if self.paths[path].data.in_flight.ack_eliciting == 0 && self.peer_completed_address_validation() {
			// There is nothing to detect lost, so no timer is set. However, the client needs to arm
			// the timer if the server might be blocked by the anti-amplification limit.
			self.paths[path].timers.stop(PathTimer::LossDetection);
			return;
		}

		// Determine which PN space to arm PTO for.
		// Calculate PTO duration
		if let Some((timeout, _)) = self.pto_time_and_space(now, path) {
			self.paths[path].timers.set(PathTimer::LossDetection, timeout);
		} else {
			self.paths[path].timers.stop(PathTimer::LossDetection);
		}
	}

	/// Probe Timeout
	pub(super) fn pto(&self, path: R::Path, space: SpaceId) -> Duration {
		self.paths[path].data.rtt.pto_base() + self.pto_ack_delay(space)
	}

	/// How long `path` gets to validate: three probe timeouts (RFC 9000 section 8.2.4), floored
	/// while it has no RTT sample ([`RttEstimator::validation_pto_base`])
	pub(super) fn validation_window(&self, path: R::Path) -> Duration {
		3 * (self.paths[path].data.rtt.validation_pto_base() + self.pto_ack_delay(SpaceId::Data))
	}

	/// The longest probe timeout of the open paths, which a deadline that is the connection's
	/// takes, as packets in flight on the slowest path still count (RFC 10069 sections 2.5 and
	/// 2.6); on one path, that path's
	///
	/// An abandoned path counts only for its own drain (`Conn::abandon`): it carries nothing more,
	/// and one waiting on the peer's PATH_ABANDON keeps its last RTT for as long as it waits.
	pub(super) fn max_pto(&self, space: SpaceId) -> Duration {
		let base = self.paths.fold(Duration::ZERO, |max, p| match p.is_open() {
			true => max.max(p.data.rtt.pto_base()),
			false => max,
		});
		base + self.pto_ack_delay(space)
	}

	/// What a probe timeout in `space` allows the peer to delay its acknowledgements
	fn pto_ack_delay(&self, space: SpaceId) -> Duration {
		match space {
			SpaceId::Initial | SpaceId::Handshake => Duration::ZERO,
			SpaceId::Data => self.ack_frequency.max_ack_delay_for_pto(),
		}
	}

	/// Forget the 1-RTT packets numbered in `range` that `path` sent on a 4-tuple it gave up, and
	/// queue what they carried to go out again
	#[cold]
	#[inline(never)]
	pub(super) fn requeue_sent(&mut self, path: R::Path, range: impl RangeBounds<u64>) {
		let space = &mut self.paths[path].spaces[SpaceId::Data];
		debug_assert!(
			space
				.sent_packets
				.range(..)
				.is_sorted_by_key(|(_, info)| info.path_generation),
			"each 4-tuple's packets form one run"
		);
		for (packet, info) in space.sent_packets.take_range(range) {
			let space = &mut self.paths[path].spaces[SpaceId::Data];
			space.ecn_prior_forgotten += u64::from(info.ecn);
			// A probe's duplicates leave the loss of their data to the originals
			if !info.bandwidth_probe {
				for frame in info.stream_frames {
					self.streams.retransmit(frame);
				}
			}
			self.ack_frequency.on_lost(R::id(path), packet);
			self.spaces.data.pending.requeue(info.retransmits, &self.streams);
			if let Some(frames) = self.paths[path].route.take_sent(packet)
				&& let Some(conn) = R::many(self)
			{
				conn.requeue_path_frames(frames);
			}
		}
	}
}
