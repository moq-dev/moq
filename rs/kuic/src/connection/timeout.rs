//! Expiring timers, the idle timeout, and probing a quiet peer.

use std::cmp;

use tracing::{debug, trace};

#[cfg(doc)]
use super::keep_alive;
use super::{
	Conn,
	error::Error,
	packet_builder::PacketBuilder,
	paths::PathState,
	populate::SentFrames,
	recovery::MAX_TRACKED_PROBES,
	route::{Paths, Route},
	state::Phase,
	timer::{PathTimer, Timer},
};
#[cfg(doc)]
use crate::Limits;
use crate::{
	Duration, Instant, MAX_CID_SIZE, Transmit,
	coding::BufMutExt,
	frame,
	packet::SpaceId,
	shared::{EcnCodepoint, EndpointEventInner},
	transport,
};

/// The most a keep-alive probe takes, which the send rate cap must allow before it goes: a short
/// header, a PING, optional IMMEDIATE_ACK, header protection padding, and a 16-byte AEAD tag
const KEEP_ALIVE_PROBE_SIZE: u64 = (1 + MAX_CID_SIZE + 4 + 6 + 16) as u64;

impl<R: Route> Conn<R> {
	pub fn handle_timeout(&mut self, now: Instant) {
		if !self.state.is_closed()
			&& self
				.streams
				.receive_rate_deadline()
				.is_some_and(|deadline| deadline <= now)
			&& self.streams.grant_receive_rate(now)
		{
			self.spaces.data.pending.max_data = true;
		}
		self.bandwidth_probe.handle_timeout(now);
		self.paths.for_each_mut(|p| p.data.rtt_window.expire(now));
		// The idle timeout ends every path's timers, so it goes ahead of them
		if self.timers.is_expired(Timer::Idle, now) {
			self.timers.stop(Timer::Idle);
			trace!(timer = ?Timer::Idle, "timeout");
			self.kill(match self.state.is_handshake() {
				true => Error::HandshakeTimeout,
				false => Error::TimedOut,
			});
		}
		// A path's timer may open or close another, so each is found after the last one handled
		let mut next = Some(self.paths.lowest());
		while let Some(path) = next {
			self.handle_path_timeout(now, path);
			next = self.paths.after(path);
		}
		for &timer in &Timer::VALUES {
			if !self.timers.is_expired(timer, now) {
				continue;
			}
			self.timers.stop(timer);
			trace!(timer = ?timer, "timeout");
			match timer {
				Timer::Idle => unreachable!("handled ahead of the paths"),
				Timer::Close => self.drain(),
				Timer::Stale => {
					if let Some(interval) = self.stale_interval() {
						match self.liveness.stale_deadline(interval) {
							// Only ACK progress moves the timer, so it may fire early
							Some(at) if at > now => self.timers.set(Timer::Stale, at),
							Some(_) => {
								self.liveness.on_timeout(now, interval);
								debug!("peer is stale");
								self.streams.waits.wake_stale();
							}
							None => {}
						}
					}
				}
				Timer::KeyDiscard => {
					self.prev_crypto = None;
				}
				Timer::Pacing => trace!("pacing timer expired"),
				Timer::KeepAliveProbe => trace!("send rate cap allows the keep-alive probe"),
				Timer::PushNewCid => {
					// Update the `retire_prior_to` field in the NEW_CONNECTION_ID frames of each path
					// whose CIDs expired, but an abandoned one's, which the peer sends on no more
					let paths = &self.paths;
					for (path, cids) in self.cids.iter_mut() {
						if paths.get(path).is_some_and(|p| !p.is_open()) {
							continue;
						}
						let cids = &mut cids.local;
						if cids.next_timeout().is_none_or(|at| at > now) {
							continue;
						}
						let num_new_cid = cids.on_cid_timeout().into();
						if !self.state.is_closed() {
							cids.request(num_new_cid);
							trace!(
								"push a new cid to peer RETIRE_PRIOR_TO field {}",
								cids.retire_prior_to()
							);
							self.endpoint_events.push_back(EndpointEventInner::NeedIdentifiers(
								R::id(path),
								now,
								num_new_cid,
							));
						}
					}
					// The next expiry, of whichever path's CIDs expire next, which need not be the
					// one the timer was armed for
					self.reset_cid_retirement();
				}
			}
		}
		// A loss, or a probe of the packets in flight, may have queued a retired connection ID again
		self.forget_retired_new_cids();
		self.streams.settle_grants(now, self.state.is_closed());
		self.observe_waits(now);
	}

	/// Process the expired timers of `path`
	fn handle_path_timeout(&mut self, now: Instant, path: R::Path) {
		if self.paths[path].next_timeout().is_none_or(|at| at > now) {
			return;
		}
		// Its timers may leave it owing a probe, a challenge, or acknowledgements
		self.may_owe(path);
		for timer in PathTimer::VALUES {
			// A timer may abandon the path, or close the connection
			let Some(p) = self.paths.get_mut(path) else {
				return;
			};
			if !p.timers.is_expired(timer, now) {
				continue;
			}
			p.timers.stop(timer);
			trace!(?timer, %path, "timeout");
			match timer {
				PathTimer::LossDetection => {
					self.on_loss_detection_timeout(now, path);
					// A loss shrinks the window the request derives from
					self.check_ack_frequency(path);

					let p = &mut self.paths[path];
					self.qlog
						.emit_recovery_metrics(p.pto_count, &mut p.data, now, self.orig_dst_cid);
				}
				PathTimer::PathValidation => self.validation_timeout(now, path),
				PathTimer::KeepAlive => self.probe(now, path),
				PathTimer::MaxAckDelay => {
					trace!(%path, "max ack delay reached");
					// This timer is only armed in the Data space
					self.paths[path].spaces[SpaceId::Data]
						.pending_acks
						.on_max_ack_delay_timeout()
				}
			}
		}
		if let Some(conn) = R::many(self) {
			conn.handle_route_timeout(now, R::id(path));
		}
	}

	pub(super) fn reset_idle_timeout(&mut self, now: Instant, space: SpaceId) {
		let timeout = match self.state.phase() {
			// This end's own bound, taken as configured
			Phase::Handshake(_) => Some(self.config.handshake_timeout),
			// At least three probe timeouts, so a lost probe can be repaired (RFC 9000 section 10.1)
			Phase::Established => self
				.idle_timeout
				.map(|timeout| cmp::max(timeout, 3 * self.max_pto(space))),
			Phase::Closed { .. } | Phase::Draining { .. } | Phase::Drained => None,
		};
		// A deadline too far out to represent never fires.
		let deadline = timeout.and_then(|timeout| now.checked_add(timeout));
		match deadline {
			Some(deadline) => self.timers.set(Timer::Idle, deadline),
			None => self.timers.stop(Timer::Idle),
		}
	}

	/// An ACK of `path` proved the peer heard us at `heard_us` or later. Count only flight left after
	/// this ACK's loss detection, on the current data path.
	pub(super) fn on_ack_progress(&mut self, now: Instant, path: R::Path, heard_us: Instant) {
		let data_path = R::data_path(self);
		let p = &self.paths[data_path];
		let remaining = p.data.in_flight.ack_eliciting > 0 && p.spaces[SpaceId::Data].has_in_flight();
		if self
			.liveness
			.on_ack_progress(now, heard_us, R::id(path) == R::id(data_path), remaining)
		{
			self.streams.waits.wake_stale();
		}
		self.arm_keep_alive(Some(path));
	}

	/// Whether an ACK about to go out should ask for one back, see [`keep_alive::Liveness::wants_proof`]
	///
	/// Out of line, as `transmit_on` runs for every packet but asks only for one that is all ACKs.
	#[inline(never)]
	pub(super) fn wants_proof(&self, now: Instant) -> bool {
		self.probe_interval()
			.is_some_and(|interval| self.liveness.wants_proof(now, interval))
	}

	/// The interval to probe an unheard peer at, once established: the configured
	/// [`Limits::ping_interval`] if it is shorter than the effective idle timeout, else one
	/// derived from that timeout (see [`transport::ping_interval`])
	///
	/// The peer can only shorten it: never longer than [`Self::stale_interval`], or a healthy idle
	/// peer would turn stale before its probe.
	fn probe_interval(&self) -> Option<Duration> {
		let interval = self.interval_within(self.idle_timeout)?;
		match self.config.idle_timeout {
			// The negotiated timeout is no longer than ours, so neither is the interval
			Some(_) => Some(interval),
			None => self.stale_interval().map(|stale| interval.min(stale)),
		}
	}

	/// The interval the peer turns stale after twice of, once established: what
	/// [`Self::probe_interval`] would be if the peer advertised no idle timeout
	///
	/// A peer advertising a short one is probed sooner, but doesn't decide when it counts as stale.
	pub(super) fn stale_interval(&self) -> Option<Duration> {
		self.interval_within(self.config.idle_timeout)
	}

	/// The interval to probe at under `idle_timeout`
	fn interval_within(&self, idle_timeout: Option<Duration>) -> Option<Duration> {
		match self.state.phase() {
			Phase::Established => {
				// The deadline the idle timer keeps (see `reset_idle_timeout`), never under three
				// probe timeouts, so a peer advertising a tiny idle timeout can't set the probe rate.
				// Our PTO counts the peer's max_ack_delay while its idle timer counts ours, so a peer
				// pairing a tiny idle timeout with a far larger max_ack_delay can time out between our
				// probes. Left as is: only a peer that sends nothing itself is hit, it closes only its own
				// connection, and RFC 9000 section 10.1.2 leaves keep-alive to the end that wants it.
				let idle_timeout = idle_timeout.map(|timeout| cmp::max(timeout, 3 * self.max_pto(SpaceId::Data)));
				Some(transport::ping_interval(self.ping_interval, idle_timeout))
			}
			_ => None,
		}
	}

	/// When `path` is next due a probe: once the peer has been unheard on it for the jittered
	/// interval or, on the data path, once [`keep_alive::Liveness::outbound_due`] says so, and no
	/// sooner than the jittered interval after the last ack-eliciting send
	///
	/// `None` for a deadline too far out to represent, which never fires.
	fn keep_alive_due(&self, path: R::Path, interval: Duration) -> Option<Instant> {
		let after = self.keep_alive_jitter.probe_after(interval);
		let p = &self.paths[path];
		let mut due = p.route.heard(self.liveness.heard).checked_add(after)?;
		if R::id(path) == R::id(R::data_path(self))
			&& let Some(outbound) = self.liveness.outbound_due(interval)
		{
			due = due.min(outbound);
		}
		match p.spaces[SpaceId::Data].time_of_last_ack_eliciting_packet {
			Some(sent) => Some(due.max(sent.checked_add(after)?)),
			None => Some(due),
		}
	}

	/// Arm the probe timer of `path`, or of every path when `None`, and the connection's stale timer
	///
	/// Called when ACK progress or the probe interval changes them. Packets heard or sent since only
	/// put the deadlines off, so neither pays for a timer: each is checked again when it fires, which
	/// is also when a path that took over the data picks up the probe it now owes.
	pub(super) fn arm_keep_alive(&mut self, path: Option<R::Path>) {
		let Some(interval) = self.probe_interval() else {
			self.paths.for_each_mut(|p| p.timers.stop(PathTimer::KeepAlive));
			self.timers.stop(Timer::Stale);
			return;
		};
		let arm = |conn: &mut Self, path| {
			if path != R::ZERO && !conn.sends_on(path) {
				return;
			}
			let due = conn.keep_alive_due(path, interval);
			let p = &mut conn.paths[path];
			match due.filter(|_| p.is_open()) {
				Some(at) => p.timers.set(PathTimer::KeepAlive, at),
				None => p.timers.stop(PathTimer::KeepAlive),
			}
		};
		match path {
			Some(path) => arm(self, path),
			None => {
				let mut next = Some(self.paths.lowest());
				while let Some(path) = next {
					arm(self, path);
					next = self.paths.after(path);
				}
			}
		}
		self.arm_stale();
	}

	pub(super) fn arm_stale(&mut self) {
		let deadline = self
			.stale_interval()
			.and_then(|interval| self.liveness.stale_deadline(interval));
		match deadline {
			Some(at) => self.timers.set(Timer::Stale, at),
			_ => self.timers.stop(Timer::Stale),
		}
	}

	/// Probe `path` if it is due by now ([`Self::keep_alive_due`]), then check again when it next is
	///
	/// Even a capped PTO can exceed the probe interval on a long path. Keep probing at the
	/// requested interval when the congestion window is full or nothing is in flight.
	fn probe(&mut self, now: Instant, path: R::Path) {
		let Some(interval) = self.probe_interval() else {
			return;
		};
		let mut due = self.keep_alive_due(path, interval);
		if due.is_some_and(|at| at <= now) {
			trace!("queueing keep-alive probe");
			// See `send_keep_alive_probe` for why it skips the congestion window and pacer.
			self.paths[path].keep_alive_probe = true;
			due = now.checked_add(self.keep_alive_jitter.probe_after(interval));
		}
		if let Some(at) = due {
			self.paths[path].timers.set(PathTimer::KeepAlive, at);
		}
	}

	/// Send the PING probe [`Self::probe`] or a probe timeout at its backoff cap queued, ahead of
	/// anything the congestion window or pacer holds back
	///
	/// A dead path leaves the window full of packets nothing acknowledges, and the handshake's
	/// backed-off PTO can fall past the idle timeout, so the probe skips both, as a PTO's probe
	/// skips the window; the send rate cap, a local policy rather than the path's, still holds it.
	/// It carries a PING and, when negotiated, IMMEDIATE_ACK. Without stream data it adds only a
	/// few dozen bytes per probe until the idle timeout closes the connection. Probes stay tracked
	/// so an outage's losses count toward persistent congestion, but only the latest
	/// [`MAX_TRACKED_PROBES`]: nothing would ever remove them from a peer that keeps talking
	/// without acknowledging. An ACK of a forgotten one still proves the peer heard.
	pub(super) fn send_keep_alive_probe(&mut self, now: Instant, path: R::Path, buf: &mut Vec<u8>) -> Option<Transmit> {
		if !self.paths[path].keep_alive_probe || self.spaces.data.crypto.is_none() {
			return None;
		}
		// A path not yet validated gets its probe once it can afford one.
		if self.paths[path]
			.data
			.anti_amplification_blocked(u64::from(self.config.min_mtu))
		{
			return None;
		}
		let dst_cid = self.cids[path].remote.as_ref()?.active();
		// The send rate cap holds it as it holds a PTO's probe: the cap refills with time, so the
		// probe only waits.
		if let Some(at) = self
			.send_rate
			.as_mut()
			.and_then(|cap| cap.delay(now, KEEP_ALIVE_PROBE_SIZE))
		{
			self.timers.set(Timer::KeepAliveProbe, at);
			return None;
		}
		self.paths[path].keep_alive_probe = false;
		// Another path's probe the cap held back still waits on the timer
		if !self.paths.fold(false, |held, p| held || p.keep_alive_probe) {
			self.timers.stop(Timer::KeepAliveProbe);
		}
		let p = &mut self.paths[path];
		if p.keep_alive_probes_sent.len() >= MAX_TRACKED_PROBES
			&& let Some(old) = p.keep_alive_probes_sent.pop_front()
			&& let Some(packet) = p.spaces[SpaceId::Data].sent_packets.remove(old)
		{
			p.remove_in_flight(&packet);
		}

		let buf_capacity = usize::from(self.paths[path].data.current_mtu());
		buf.reserve(buf_capacity);
		let builder = PacketBuilder::new(now, path, SpaceId::Data, dst_cid, buf, buf_capacity, 0, true, self)?;
		trace!("sending keep-alive probe");
		buf.write(frame::FrameType::PING);
		self.stats.frame_tx.ping += 1;
		// The peer's ACK delay can outlast the interval until we would mark it stale.
		if self.peer_supports_ack_frequency() {
			buf.write(frame::FrameType::IMMEDIATE_ACK);
			self.stats.frame_tx.immediate_ack += 1;
		}
		self.paths[path].keep_alive_probes_sent.push_back(builder.exact_number);
		builder.finish_and_track(
			now,
			self,
			Some(SentFrames {
				non_retransmits: true,
				..SentFrames::default()
			}),
			buf,
		);
		self.paths[path].data.total_sent = self.paths[path].data.total_sent.saturating_add(buf.len() as u64);
		self.stats.udp_tx.on_sent(1, buf.len());
		Some(Transmit {
			remote: self.paths[path].data.remote,
			size: buf.len(),
			ecn: self.paths[path].data.sending_ecn.then_some(EcnCodepoint::Ect0),
			segment_size: None,
			local_ip: R::local(self, path),
			local: R::local_handle(self, path),
		})
	}
}
