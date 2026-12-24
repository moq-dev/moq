use std::{
	cmp,
	collections::VecDeque,
	mem,
	net::{IpAddr, SocketAddr},
};

use tracing::trace;

use super::{
	CongestionLimit, PathStats,
	mtud::MtuDiscovery,
	route::Route,
	spaces::{NumberSpace, PacketNumberFilter, PathFrames, SentPacket, Spaces},
	timer::{PathTimer, PathTimerTable},
};
use crate::{
	ConnectionId, Duration, Instant, MIN_INITIAL_SIZE, TIMER_GRANULARITY, congestion, frame, packet::SpaceId,
	path::Id as PathId, transport,
};

use qlog::events::{ExData, quic::RecoveryMetricsUpdated};

/// The most a late ACK raises a path's packet threshold to; a configured threshold may start higher
///
/// Past it, a gap is left to the time threshold. Uncapped, one packet the peer acknowledges late,
/// or a path that delivers a burst late, could raise the threshold past the packets a congestion
/// window holds, where packet threshold detection never fires and every loss waits out 9/8 RTT.
/// 20 is Cloudflare quiche's `MAX_PACKET_THRESHOLD`: about a 30 KB window at a 1,500-byte MTU.
const MAX_REORDERING: u32 = 20;

/// A client may leave its source unbound, and sockets without packet info omit the destination.
/// A dual-stack socket and a forwarder can report the same IPv4 address in different forms.
pub(super) fn same_local(a: Option<IpAddr>, b: Option<IpAddr>) -> bool {
	match (a, b) {
		(Some(a), Some(b)) => a.to_canonical() == b.to_canonical(),
		_ => true,
	}
}

/// An unanswered PATH_CHALLENGE
#[derive(Clone, Copy)]
pub(super) struct Challenge {
	pub(super) token: u64,
	/// A packet of its own is still due for it; after that, it only rides along with the path's
	/// other frames
	pub(super) pending: bool,
	/// A datagram carrying it was shorter than `min_mtu`, so its response validates the address
	/// but not the path's MTU
	pub(super) short: bool,
}

impl Challenge {
	pub(super) fn new(token: u64) -> Self {
		Self {
			token,
			pending: true,
			short: false,
		}
	}
}

/// One report per validated tuple. Packet numbers are unique in this path's data space,
/// so a loss can only re-arm the latest report. An acknowledged number never fires again.
#[derive(Default, Clone, Copy)]
pub(super) enum Report {
	#[default]
	None,
	Pending(crate::VarInt),
	Sent {
		sequence: crate::VarInt,
		packet: u64,
	},
}

/// Description of a particular network path
pub(super) struct PathData {
	pub(super) remote: SocketAddr,
	pub(super) report: Report,
	pub(super) rtt: RttEstimator,
	/// Whether we're enabling ECN on outgoing packets
	pub(super) sending_ecn: bool,
	/// Congestion controller state
	pub(super) congestion: Box<dyn congestion::Controller>,
	/// The delivery counters stamped on every packet the controller hears of, built, cloned, and
	/// reset with it.
	pub(super) delivery: congestion::Delivery,
	/// The PATH_CHALLENGE validating this path, until it is answered or abandoned
	pub(super) challenge: Option<Challenge>,
	/// Whether we're certain the peer can both send and receive on this address
	///
	/// Initially equal to `use_stateless_retry` for servers, and becomes false again on every
	/// migration. Always true for clients.
	pub(super) validated: bool,
	/// Total size of all UDP datagrams sent on this path
	pub(super) total_sent: u64,
	/// Total size of all UDP datagrams received on this path
	pub(super) total_recvd: u64,
	/// The state of the MTU discovery process
	pub(super) mtud: MtuDiscovery,
	/// Packet number of the first packet sent after an RTT sample was collected on this path
	///
	/// Used in persistent congestion determination.
	pub(super) first_packet_after_rtt_sample: Option<(SpaceId, u64)>,
	pub(super) in_flight: InFlight,
	/// How far past a packet an acknowledgement may reach before the packet counts as lost: the
	/// configured packet threshold, raised to the farthest reordering a late ACK showed here, up
	/// to `MAX_REORDERING` (RFC 9002 section 6.1.1)
	pub(super) reordering: u32,
	/// The first 1-RTT packet number not sent before this 4-tuple took over the path: those tracked
	/// below it went to an earlier one, and those from it on to this one or a later one
	pub(super) first_packet: u64,

	/// Snapshot of the qlog recovery metrics
	recovery_metrics: RecoveryMetrics,

	/// Tag uniquely identifying a path in a connection
	generation: u64,
}

/// Builds the configured congestion controller for a path starting now at `mtu` and `rtt`,
/// randomized from `seed`.
fn build_congestion(
	now: Instant,
	mtu: u16,
	rtt: Duration,
	seed: u64,
	config: &transport::Config,
) -> Box<dyn congestion::Controller> {
	let mut init = congestion::Init::new(now, mtu, rtt);
	init.seed = seed;
	config.congestion.clone().build(init)
}

impl PathData {
	pub(super) fn new(
		remote: SocketAddr,
		allow_mtud: bool,
		peer_max_udp_payload_size: Option<u16>,
		generation: u64,
		now: Instant,
		seed: u64,
		config: &transport::Config,
	) -> Self {
		let initial_mtu = config.get_initial_mtu();
		let mut mtud = if allow_mtud && config.mtu_discovery {
			MtuDiscovery::new(initial_mtu, config.min_mtu, transport::mtu::Config::default())
		} else {
			MtuDiscovery::disabled(initial_mtu, config.min_mtu)
		};
		// A migration's new path already knows the peer's limit, which binds with or without
		// discovery.
		if let Some(peer_max_udp_payload_size) = peer_max_udp_payload_size {
			mtud.on_peer_max_udp_payload_size_received(peer_max_udp_payload_size);
		}
		Self {
			remote,
			report: Report::None,
			rtt: RttEstimator::new(config.initial_rtt),
			sending_ecn: true,
			// Sized for the MTU discovery starts at, which a known peer limit may have lowered
			congestion: build_congestion(now, mtud.current_mtu(), config.initial_rtt, seed, config),
			delivery: congestion::Delivery::default(),
			challenge: None,
			validated: false,
			total_sent: 0,
			total_recvd: 0,
			mtud,
			first_packet_after_rtt_sample: None,
			in_flight: InFlight::new(),
			reordering: config.packet_threshold,
			first_packet: 0,
			recovery_metrics: RecoveryMetrics::default(),
			generation,
		}
	}

	pub(super) fn from_previous(remote: SocketAddr, prev: &Self, generation: u64) -> Self {
		Self {
			remote,
			report: Report::None,
			rtt: prev.rtt,
			sending_ecn: true,
			congestion: prev.congestion.clone_box(),
			delivery: prev.delivery.clone(),
			challenge: None,
			validated: false,
			total_sent: 0,
			total_recvd: 0,
			mtud: prev.mtud.fork(),
			first_packet_after_rtt_sample: prev.first_packet_after_rtt_sample,
			in_flight: InFlight::new(),
			reordering: prev.reordering,
			first_packet: 0,
			recovery_metrics: prev.recovery_metrics.clone(),
			generation,
		}
	}

	/// Resets RTT, reordering, congestion control, pacing and MTU states.
	///
	/// This is useful when it is known the underlying path has changed.
	#[cfg(test)]
	pub(super) fn reset(&mut self, now: Instant, seed: u64, config: &transport::Config) {
		self.rtt = RttEstimator::new(config.initial_rtt);
		self.reordering = config.packet_threshold;
		self.mtud.reset(config.get_initial_mtu(), config.min_mtu);
		self.rebuild_congestion(now, seed, config);
	}

	/// Replace the controller with one `config` builds for this 4-tuple as measured at `now`, with
	/// fresh delivery counters for it to stamp
	pub(super) fn rebuild_congestion(&mut self, now: Instant, seed: u64, config: &transport::Config) {
		self.congestion = build_congestion(now, self.mtud.current_mtu(), self.rtt.get(), seed, config);
		self.delivery = congestion::Delivery::default();
	}

	/// Indicates whether we're a server that hasn't validated the peer's address and hasn't
	/// received enough data from the peer to permit sending `bytes_to_send` additional bytes
	pub(super) fn anti_amplification_blocked(&self, bytes_to_send: u64) -> bool {
		self.anti_amplification_budget()
			.is_some_and(|budget| budget < bytes_to_send)
	}

	/// What the anti-amplification limit still lets this path send, or `None` once it is validated
	pub(super) fn anti_amplification_budget(&self) -> Option<u64> {
		(!self.validated).then(|| (self.total_recvd * 3).saturating_sub(self.total_sent))
	}

	/// Returns the path's current MTU
	pub(super) fn current_mtu(&self) -> u16 {
		self.mtud.current_mtu()
	}

	/// Whether the congestion window has no room for another datagram
	pub(super) fn window_full(&self) -> bool {
		let room = self.congestion.window().saturating_sub(self.in_flight.bytes);
		room < u64::from(self.current_mtu())
	}

	/// Remove `packet` with number `pn` from this path's congestion control counters, or return
	/// `false` if `pn` was sent before this path was established.
	pub(super) fn remove_in_flight(&mut self, packet: &SentPacket) -> bool {
		if packet.path_generation != self.generation {
			return false;
		}
		self.in_flight.remove(packet);
		true
	}

	pub(super) fn qlog_recovery_metrics(&mut self, pto_count: u32) -> Option<RecoveryMetricsUpdated> {
		let controller_metrics = self.congestion.metrics();

		let metrics = RecoveryMetrics {
			min_rtt: Some(self.rtt.min),
			smoothed_rtt: Some(self.rtt.get()),
			latest_rtt: Some(self.rtt.latest),
			rtt_variance: Some(self.rtt.var),
			pto_count: Some(pto_count),
			bytes_in_flight: Some(self.in_flight.bytes),
			packets_in_flight: Some(self.in_flight.ack_eliciting),

			congestion_window: Some(controller_metrics.congestion_window),
			ssthresh: controller_metrics.ssthresh,
			// qlog reports bits per second; the controller reports bytes.
			pacing_rate: controller_metrics.pacing_rate.map(|rate| rate.saturating_mul(8)),
		};

		let event = metrics.to_qlog_event(&self.recovery_metrics);
		self.recovery_metrics = metrics;
		event
	}

	pub(super) fn generation(&self) -> u64 {
		self.generation
	}
}

/// A path of the connection: loss recovery, congestion, and the 4-tuple it runs on
///
/// Without multipath, path 0 is the only one, and the connection runs exactly as RFC 9000 has it.
pub(super) struct Path<R: Route> {
	/// The 4-tuple it runs on now
	pub(super) data: PathData,
	/// The 4-tuple before a migration and the CID it used, boxed since most paths never migrate
	pub(super) prev: Option<Box<(ConnectionId, PathData, Option<IpAddr>)>>,
	/// Its packet number spaces; only path 0 uses the Initial and Handshake ones
	pub(super) spaces: Spaces,
	/// Which of its 1-RTT packet numbers to skip
	pub(super) packet_number_filter: PacketNumberFilter,
	pub(super) timers: PathTimerTable,
	/// Responses to PATH_CHALLENGE frames received on it
	pub(super) responses: PathResponses,
	/// The number of times a PTO has been sent without receiving an ack.
	pub(super) pto_count: u32,
	/// When the latest probe timeout fired. The next counts from it when nothing ack-eliciting
	/// went out since, as when the send rate cap holds the probe back: a capped backoff would
	/// otherwise leave the deadline in the past and fire it again at once.
	pub(super) pto_fired: Option<Instant>,
	/// When to resend data its latest ack-eliciting packet put near a deadline, if that is sooner
	/// than its probe timeout; see [`Conn::guard_tail`](super::Conn::guard_tail)
	pub(super) tail_probe: Option<Instant>,
	/// Whether a packet from the peer has authenticated on it since its last ack-eliciting 1-RTT
	/// packet went out. Kept in event order: a packet handled and one sent in the same poll share
	/// an instant.
	pub(super) heard_since_sent: bool,
	/// A probe timed out with the peer unheard since the packet it probed for went out, so the
	/// path may have been down: the next packet heard brings the next probe forward.
	pub(super) probe_when_heard: bool,
	/// Whether the most recently received packet had an ECN codepoint set
	pub(super) receiving_ecn: bool,
	/// Whether the last transmit on it ran out of data because there was no outgoing application
	/// data
	pub(super) app_limited: bool,
	/// Outgoing spin bit state
	pub(super) spin: bool,
	/// A PING-only probe is owed that skips the congestion window and pacer, for a keep-alive or
	/// a probe timeout at the Data space's backoff cap
	pub(super) keep_alive_probe: bool,
	/// The time we send next bundled ACK
	///
	/// The goal is to wait long enough for the peer to acknowledge our previous bundled ACK (see
	/// `next_bundled_ack_delay`). A packet-count threshold would over- or under-shoot this
	/// depending on how fast we happen to be sending, so a time threshold is used instead.
	pub(super) next_bundled_ack_time: Option<Instant>,
	/// Since when its congestion controller has held back data ready to send, and how
	pub(super) congestion_wait: Option<(Instant, CongestionLimit)>,
	/// The packet numbers of the latest [`MAX_TRACKED_PROBES`](super::MAX_TRACKED_PROBES)
	/// bare PING probes, oldest first; the next one forgets the oldest, so a peer that never
	/// acknowledges leaves no more than that many in the sent history
	pub(super) keep_alive_probes_sent: VecDeque<u64>,
	pub(super) stats: PathStats,
	/// What only its route keeps
	pub(super) route: R::PathState,
}

/// What a route keeps for each path beyond what every route does
pub(crate) trait PathState: std::fmt::Debug {
	fn new(now: Instant) -> Self;
	/// Whether the path may still carry packets
	fn is_open(&self) -> bool;
	/// An authenticated packet arrived on the path at `now`
	fn on_heard(&mut self, now: Instant);
	/// When the peer was last heard on the path, given when it was on any, `connection`
	fn heard(&self, connection: Instant) -> Instant;
	/// Take the multipath frames its 1-RTT packet `pn` carried, once acknowledged or lost
	fn take_sent(&mut self, pn: u64) -> Option<PathFrames>;
	/// An ack-eliciting 1-RTT packet left on the path at `now`
	fn on_sent(&mut self, now: Instant);
	/// The peer acknowledged a 1-RTT packet on the path it had not before, returning whether that
	/// ended its silence
	fn on_acked(&mut self) -> bool;
	/// The path moved to another 4-tuple, so its probe timeouts count from what goes there
	fn on_moved(&mut self);
	/// 1-RTT packet `pn` carries a PATH_RESPONSE on the path
	fn on_response_sent(&mut self, pn: u64);
	/// When the first ack-eliciting 1-RTT packet since the peer last acknowledged anything new on
	/// the path left, if the route counts a probe timeout that decides whether it went silent from
	/// it: only while the path answers
	fn unacked_since(&self) -> Option<Instant>;
	/// The earliest of the route's own timers for the path
	fn next_timeout(&self) -> Option<Instant>;
	/// When the route's own pacing deadline for the path releases its sends, if it keeps one
	#[cfg(test)]
	fn pacing(&self) -> Option<Instant>;
	/// Stop the route's own timers for the path
	fn stop_timers(&mut self);
}

/// A one-path connection keeps nothing more: its one path is open while the connection lives
/// and is heard whenever the connection is
impl PathState for () {
	#[inline(always)]
	fn new(_: Instant) -> Self {}

	#[inline(always)]
	fn is_open(&self) -> bool {
		true
	}

	#[inline(always)]
	fn on_heard(&mut self, _: Instant) {}

	#[inline(always)]
	fn heard(&self, connection: Instant) -> Instant {
		connection
	}

	#[inline(always)]
	fn take_sent(&mut self, _: u64) -> Option<PathFrames> {
		None
	}

	#[inline(always)]
	fn on_sent(&mut self, _: Instant) {}

	#[inline(always)]
	fn on_acked(&mut self) -> bool {
		false
	}

	#[inline(always)]
	fn on_moved(&mut self) {}

	#[inline(always)]
	fn on_response_sent(&mut self, _: u64) {}

	#[inline(always)]
	fn unacked_since(&self) -> Option<Instant> {
		None
	}

	#[inline(always)]
	fn next_timeout(&self) -> Option<Instant> {
		None
	}

	#[cfg(test)]
	fn pacing(&self) -> Option<Instant> {
		None
	}

	#[inline(always)]
	fn stop_timers(&mut self) {}
}

impl<R: Route> Path<R> {
	pub(super) fn new(
		data: PathData,
		spaces: Spaces,
		packet_number_filter: PacketNumberFilter,
		route: R::PathState,
	) -> Self {
		Self {
			data,
			prev: None,
			spaces,
			packet_number_filter,
			timers: PathTimerTable::default(),
			responses: PathResponses::default(),
			pto_count: 0,
			pto_fired: None,
			tail_probe: None,
			heard_since_sent: false,
			probe_when_heard: false,
			receiving_ecn: false,
			app_limited: false,
			spin: false,
			keep_alive_probe: false,
			next_bundled_ack_time: None,
			congestion_wait: None,
			keep_alive_probes_sent: VecDeque::new(),
			stats: PathStats::default(),
			route,
		}
	}

	/// Whether it may still carry packets: always without multipath
	#[inline(always)]
	pub(super) fn is_open(&self) -> bool {
		self.route.is_open()
	}

	/// Whether it has any of its own frames to send while it carries no data: its
	/// acknowledgements, probes, challenges, and responses, which is all `Conn::transmit_on` sends
	/// on such a path, so an idle one is passed over, as a backup is between its keep-alive probes
	#[inline]
	pub(super) fn owes_own_frames(&self) -> bool {
		let numbers = &self.spaces.data;
		self.keep_alive_probe
			|| numbers.loss_probes > 0
			|| numbers.ping_pending
			|| numbers.immediate_ack_pending
			|| numbers.pending_acks.can_send()
			|| self.probes_due()
			// Only path 0 holds the handshake's spaces, until it is confirmed
			|| self.spaces.has(SpaceId::Initial)
	}

	/// Path-local probing frames that can trigger a packet of their own.
	#[inline]
	pub(super) fn probes_due(&self) -> bool {
		!self.responses.is_empty()
			|| matches!(self.data.report, Report::Pending(_))
			|| self.data.challenge.is_some_and(|challenge| challenge.pending)
			|| self
				.prev
				.as_deref()
				.is_some_and(|(_, prev, _)| prev.challenge.is_some_and(|challenge| challenge.pending))
	}

	/// The 4-tuple a packet sent on `generation` counts against: the previous one if it went
	/// there, otherwise the current one
	pub(super) fn sent_data(&mut self, generation: u64) -> &mut PathData {
		match self.prev.as_deref_mut() {
			Some((_, prev, _)) if prev.generation() == generation => prev,
			_ => &mut self.data,
		}
	}

	/// Account for a transmission, including the padded ACK it may displace.
	/// The packet space survives a migration, so the displaced packet may still
	/// count against the previous address.
	pub(super) fn sent(&mut self, space: SpaceId, pn: u64, packet: SentPacket) {
		self.data.in_flight.insert(&packet);
		if let Some(forgotten) = self.spaces[space].sent_packets.insert(pn, packet) {
			self.remove_in_flight(&forgotten);
		}
	}

	/// Hand each of its 4-tuples to a controller `config` builds from what that 4-tuple measured,
	/// seeding each with `seed`
	///
	/// The new controllers hear nothing of the packets sent before: the old stamps go unread, a
	/// late ACK of an earlier loss undoes no response of theirs, and an ACK of one of those packets
	/// bounds the CE marks that may be the old controllers' (`NumberSpace::controller_since`).
	pub(super) fn rebuild_congestion(
		&mut self,
		now: Instant,
		mut seed: impl FnMut() -> u64,
		config: &transport::Config,
	) {
		// The old controller's wait ends with it, as a replaced 4-tuple's does.
		self.observe_congestion(now, true);
		self.data.rebuild_congestion(now, seed(), config);
		if let Some((_, prev, _)) = self.prev.as_deref_mut() {
			prev.rebuild_congestion(now, seed(), config);
		}
		let handshake = self.spaces.has(SpaceId::Initial);
		for space in SpaceId::iter().filter(|&space| handshake || space == SpaceId::Data) {
			let space = &mut self.spaces[space];
			for info in space.sent_packets.values_mut(0) {
				info.congestion = None;
			}
			space.lost_packets.forget_answers();
			space.controller_since = space.next_packet_number;
		}
	}

	/// Whether untracked 1-RTT packet `pn`, acknowledged as the largest yet, may be a probe the full
	/// [`Self::keep_alive_probes_sent`] dropped, older than all it holds, rather than an ACK-only packet
	#[cold]
	pub(super) fn forgot_probe(&self, pn: u64) -> bool {
		let probes = &self.keep_alive_probes_sent;
		probes.len() >= super::MAX_TRACKED_PROBES && probes.front().is_some_and(|&oldest| pn < oldest)
	}

	/// Update counters to account for a packet becoming acknowledged, lost, or abandoned
	pub(super) fn remove_in_flight(&mut self, packet: &SentPacket) {
		// Visit the 4-tuples from newest to oldest to find the one `packet` was sent on
		if !self.data.remove_in_flight(packet)
			&& let Some((_, prev, _)) = self.prev.as_deref_mut()
		{
			prev.remove_in_flight(packet);
		}
	}

	/// Take `info`, which the peer acknowledged, out of flight, returning what the congestion
	/// controller hears of it
	///
	/// It hears nothing while the current 4-tuple validates, so the ACKs of older ones still coming
	/// in are ignored, nor of a packet another 4-tuple sent, which carries that one's state.
	pub(super) fn on_acked(&mut self, info: &SentPacket, received: Option<Duration>) -> Option<congestion::Acked> {
		self.remove_in_flight(info);
		info.congestion
			.filter(|_| self.data.challenge.is_none() && info.path_generation == self.data.generation())
			.map(|packet| {
				let mut acked = congestion::Acked::new(info.time_sent, info.size, packet);
				acked.received = received;
				acked
			})
	}

	/// Forget the losses in `space` that `ack` shows were not, returning whether that undoes this
	/// path's congestion response; `largest_before` is the largest packet acknowledged before
	/// `ack`, so how far past a late packet the peer's ACKs had reached
	pub(super) fn spurious_loss(&mut self, ack: &frame::Ack, space: SpaceId, largest_before: Option<u64>) -> bool {
		let space = &mut self.spaces[space];
		if space.lost_packets.is_empty() {
			return false;
		}
		spurious_loss(&mut self.data, space, ack, largest_before)
	}

	/// Heard from the peer at its current address: a probe timeout that waited for that fires now
	///
	/// The timeout doubles with each probe (RFC 9002 §6.2.1), up to 2^`MAX_DATA_BACKOFF_EXPONENT`
	/// times its base, so after an outage the backed-off timer can leave a path that is back idle
	/// for several timeouts. A packet that acknowledged anything new has already reset the
	/// backoff, and one that migrated the connection left a path with nothing in flight to probe
	/// for. A `silent` path, of a closed connection or abandoned, sends no probe.
	pub(super) fn on_heard(&mut self, now: Instant, silent: bool) {
		self.heard_since_sent = true;
		if mem::take(&mut self.probe_when_heard)
			&& self.pto_count > 0
			&& self.data.in_flight.ack_eliciting > 0
			&& !silent
		{
			self.timers.set(PathTimer::LossDetection, now);
		}
	}

	/// Accrue the congestion wait up to `now`, ending it once its limit clears or at `end`, as
	/// when the 4-tuple that imposed it is replaced
	pub(super) fn observe_congestion(&mut self, now: Instant, end: bool) {
		if let Some((since, limit)) = self.congestion_wait {
			// A wait ends once its limit clears, whether or not a transmit follows at once, as
			// one may not while a driver's send buffers are full.
			let (until, cleared) = match limit {
				CongestionLimit::Window => (now, end || !self.data.window_full()),
				CongestionLimit::Pacing { until } => (now.min(until), end || now >= until),
			};
			let total = match limit {
				CongestionLimit::Window => &mut self.stats.cwnd_blocked,
				CongestionLimit::Pacing { .. } => &mut self.stats.pacing_blocked,
			};
			*total += until.saturating_duration_since(since);
			self.congestion_wait = (!cleared).then_some((until, limit));
		}
	}

	/// The earliest of its timers, if any is set
	#[inline]
	pub(super) fn next_timeout(&self) -> Option<Instant> {
		let route = self.route.next_timeout();
		match self.timers.next_timeout() {
			Some(at) => Some(route.map_or(at, |route| route.min(at))),
			None => route,
		}
	}

	/// Stop each of its timers
	pub(super) fn stop_timers(&mut self) {
		for timer in PathTimer::VALUES {
			self.timers.stop(timer);
		}
		self.route.stop_timers();
	}
}

/// [`Path::spurious_loss`] once `space` holds losses, on the 4-tuple `data` the path runs on
///
/// Out of line and route-independent, so both routes call one body and the lost history's walk
/// inlines once, as it did while the one-path route was its only caller.
#[inline(never)]
fn spurious_loss(data: &mut PathData, space: &mut NumberSpace, ack: &frame::Ack, largest_before: Option<u64>) -> bool {
	let generation = data.generation();
	let since = space.controller_since;
	let mut answered = false;
	let mut marked = 0;
	let mut prior_marked = false;
	space.lost_packets.take_acked(ack, |lost| {
		let this_path = lost.path_generation == generation;
		// A late packet still carried its mark into the peer's counts
		marked += u64::from(lost.ecn);
		prior_marked |= lost.ecn && (!this_path || lost.number < since);
		if lost.answered && this_path {
			answered = true;
			// The path delivered it this far behind a later packet, so a gap that deep is
			// reordering there, not loss. The time threshold still bounds detection.
			let overtaken = largest_before.map_or(0, |largest| largest.saturating_sub(lost.number) + 1);
			let overtaken = overtaken.min(u64::from(MAX_REORDERING)) as u32;
			data.reordering = cmp::max(data.reordering, overtaken);
		}
	});
	space.ecn_accounted += marked;
	if prior_marked {
		space.on_prior_path_acked(ack.ecn);
	}

	// Once this ACK covers every loss this path's controller answered, its response was
	// spurious. Losses it never heard, such as an earlier path's, prove nothing: a late ACK of
	// one would undo an unrelated cut.
	answered && space.lost_packets.all_spurious(generation)
}

/// One value per path of a many-path connection, in path ID order
///
/// The many-path route's map; the one-path route holds its one value in a
/// [`OnePath`](super::route::OnePath). It holds no more entries than the local path limit, so a
/// scan beats hashing. The lowest ID's entry sits inline: on one path it is the only one, and the
/// send and receive paths look a path up dozens of times per packet, so finding it costs one
/// comparison and no indirection. A connection keeps an open path, and that path's connection
/// IDs, for as long as it lives, so neither of its maps ever empties.
#[derive(Debug)]
pub(crate) struct PathMap<T> {
	first: (PathId, T),
	/// The entries after the first, in ID order
	rest: Vec<(PathId, T)>,
}

impl<T> PathMap<T> {
	pub(super) fn new(id: PathId, value: T) -> Self {
		Self {
			first: (id, value),
			rest: Vec::new(),
		}
	}

	#[inline]
	pub(super) fn get(&self, id: PathId) -> Option<&T> {
		match &self.first {
			(first, x) if *first == id => Some(x),
			_ => self.rest.iter().find(|(p, _)| *p == id).map(|(_, x)| x),
		}
	}

	#[inline]
	pub(super) fn get_mut(&mut self, id: PathId) -> Option<&mut T> {
		match &mut self.first {
			(first, x) if *first == id => Some(x),
			_ => self.rest.iter_mut().find(|(p, _)| *p == id).map(|(_, x)| x),
		}
	}

	/// The lowest ID held
	pub(super) fn lowest(&self) -> PathId {
		self.first.0
	}

	/// The lowest ID's value, which is the only one when one is held
	#[inline]
	pub(super) fn first(&self) -> &T {
		&self.first.1
	}

	/// The lowest ID held above `id`, which need not be held itself
	pub(super) fn after(&self, id: PathId) -> Option<PathId> {
		self.ids().find(|&p| p > id)
	}

	/// The lowest ID above `above`, or of all without it, whose value `f` picks, in one pass
	#[inline]
	pub(super) fn find(&self, above: Option<PathId>, mut f: impl FnMut(PathId, &T) -> bool) -> Option<PathId> {
		let past = |id: PathId| above.is_none_or(|above| id > above);
		let (first, x) = &self.first;
		if past(*first) && f(*first, x) {
			return Some(*first);
		}
		self.rest
			.iter()
			.find(|(id, x)| past(*id) && f(*id, x))
			.map(|(id, _)| *id)
	}

	/// Insert `value` for `id`, which must be absent
	pub(super) fn insert(&mut self, id: PathId, value: T) -> &mut T {
		debug_assert!(self.get(id).is_none(), "{id:?} inserted twice");
		if id < self.first.0 {
			let old = mem::replace(&mut self.first, (id, value));
			self.rest.insert(0, old);
			return &mut self.first.1;
		}
		let at = self.rest.partition_point(|(p, _)| *p < id);
		self.rest.insert(at, (id, value));
		&mut self.rest[at].1
	}

	/// Remove `id`'s entry, unless it is the last, which the map keeps
	pub(super) fn remove(&mut self, id: PathId) -> Option<T> {
		if self.first.0 != id {
			let at = self.rest.iter().position(|(p, _)| *p == id)?;
			return Some(self.rest.remove(at).1);
		}
		debug_assert!(!self.rest.is_empty(), "removing {id:?}, the last entry");
		if self.rest.is_empty() {
			return None;
		}
		let next = self.rest.remove(0);
		Some(mem::replace(&mut self.first, next).1)
	}

	/// How many entries it holds
	pub(super) fn len(&self) -> usize {
		1 + self.rest.len()
	}

	/// Every ID held, in order
	pub(super) fn ids(&self) -> impl Iterator<Item = PathId> + '_ {
		std::iter::once(self.first.0).chain(self.rest.iter().map(|(p, _)| *p))
	}

	pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = (PathId, &mut T)> {
		std::iter::once(&mut self.first)
			.chain(&mut self.rest)
			.map(|(p, value)| (*p, value))
	}

	/// Fold every value, the inline one first, without the chained iterator, which a connection on
	/// one path would pay for on every packet
	#[inline]
	pub(super) fn fold<B>(&self, init: B, mut f: impl FnMut(B, &T) -> B) -> B {
		let first = f(init, &self.first.1);
		self.rest.iter().fold(first, |acc, (_, x)| f(acc, x))
	}

	/// [`Self::fold`]'s counterpart that changes each value
	#[inline]
	pub(super) fn for_each_mut(&mut self, mut f: impl FnMut(&mut T)) {
		f(&mut self.first.1);
		self.rest.iter_mut().for_each(|(_, x)| f(x));
	}
}

impl<T> std::ops::Index<PathId> for PathMap<T> {
	type Output = T;
	#[inline]
	fn index(&self, id: PathId) -> &T {
		self.get(id).unwrap_or_else(|| missing(id))
	}
}

impl<T> std::ops::IndexMut<PathId> for PathMap<T> {
	#[inline]
	fn index_mut(&mut self, id: PathId) -> &mut T {
		self.get_mut(id).unwrap_or_else(|| missing(id))
	}
}

#[cold]
#[inline(never)]
#[expect(clippy::panic, reason = "Index and IndexMut require an existing path")]
fn missing(id: PathId) -> ! {
	panic!("no {id:?}")
}

/// Congestion metrics as described in [`recovery_metrics_updated`].
///
/// [`recovery_metrics_updated`]: https://datatracker.ietf.org/doc/html/draft-ietf-quic-qlog-quic-events.html#name-recovery_metrics_updated
#[derive(Default, Clone, PartialEq)]
#[non_exhaustive]
struct RecoveryMetrics {
	pub min_rtt: Option<Duration>,
	pub smoothed_rtt: Option<Duration>,
	pub latest_rtt: Option<Duration>,
	pub rtt_variance: Option<Duration>,
	pub pto_count: Option<u32>,
	pub bytes_in_flight: Option<u64>,
	pub packets_in_flight: Option<u64>,
	pub congestion_window: Option<u64>,
	pub ssthresh: Option<u64>,
	pub pacing_rate: Option<u64>,
}

impl RecoveryMetrics {
	/// Retain only values that have been updated since the last snapshot.
	fn retain_updated(&self, previous: &Self) -> Self {
		macro_rules! keep_if_changed {
			($name:ident) => {
				if previous.$name == self.$name {
					None
				} else {
					self.$name
				}
			};
		}

		Self {
			min_rtt: keep_if_changed!(min_rtt),
			smoothed_rtt: keep_if_changed!(smoothed_rtt),
			latest_rtt: keep_if_changed!(latest_rtt),
			rtt_variance: keep_if_changed!(rtt_variance),
			pto_count: keep_if_changed!(pto_count),
			bytes_in_flight: keep_if_changed!(bytes_in_flight),
			packets_in_flight: keep_if_changed!(packets_in_flight),
			congestion_window: keep_if_changed!(congestion_window),
			ssthresh: keep_if_changed!(ssthresh),
			pacing_rate: keep_if_changed!(pacing_rate),
		}
	}

	/// Emit a `MetricsUpdated` event containing only updated values
	fn to_qlog_event(&self, previous: &Self) -> Option<RecoveryMetricsUpdated> {
		let updated = self.retain_updated(previous);

		if updated == Self::default() {
			return None;
		}

		Some(RecoveryMetricsUpdated {
			ex_data: ExData::default(),
			min_rtt: updated.min_rtt.map(|rtt| rtt.as_micros() as f32 / 1000.0),
			smoothed_rtt: updated.smoothed_rtt.map(|rtt| rtt.as_micros() as f32 / 1000.0),
			latest_rtt: updated.latest_rtt.map(|rtt| rtt.as_micros() as f32 / 1000.0),
			rtt_variance: updated.rtt_variance.map(|rtt| rtt.as_micros() as f32 / 1000.0),
			pto_count: updated.pto_count.map(|count| count.try_into().unwrap_or(u16::MAX)),
			bytes_in_flight: updated.bytes_in_flight,
			packets_in_flight: updated.packets_in_flight,
			congestion_window: updated.congestion_window,
			ssthresh: updated.ssthresh,
			pacing_rate: updated.pacing_rate,
		})
	}
}

/// RTT estimation for a particular network path
#[derive(Copy, Clone)]
pub(super) struct RttEstimator {
	/// The most recent RTT measurement made when receiving an ack for a previously unacked packet
	latest: Duration,
	/// The smoothed RTT of the connection, computed as described in RFC6298
	smoothed: Option<Duration>,
	/// The RTT variance, computed as described in RFC6298
	var: Duration,
	/// The minimum RTT seen in the connection, ignoring ack delay.
	min: Duration,
	/// The minimum RTT less the ACK delay the peer reported in it, or zero before the first sample.
	propagation: Duration,
}

impl RttEstimator {
	pub(super) fn new(initial_rtt: Duration) -> Self {
		Self {
			latest: initial_rtt,
			smoothed: None,
			var: initial_rtt / 2,
			min: initial_rtt,
			propagation: Duration::ZERO,
		}
	}

	/// The current best RTT estimation.
	pub(super) fn get(&self) -> Duration {
		self.smoothed.unwrap_or(self.latest)
	}

	/// Conservative estimate of RTT
	///
	/// Takes the maximum of smoothed and latest RTT, as recommended
	/// in 6.1.2 of the recovery spec (draft 29).
	pub(super) fn conservative(&self) -> Duration {
		self.get().max(self.latest)
	}

	/// Minimum RTT registered so far for this estimator.
	pub(super) fn min(&self) -> Duration {
		self.min
	}

	/// When what is sent `now` reaches the peer, as far as the path has shown: half its fastest
	/// round trip later, less what the peer held its ACK for, or at once before the first sample
	///
	/// The earliest it could be, since a queue ahead of the peer only delays it, so what this finds
	/// late was. Only a path whose fastest way back is the shorter way hides some of that.
	pub(super) fn arrival(&self, now: Instant) -> Instant {
		now.saturating_add(self.propagation / 2)
	}

	/// When data first gets too late to send to a peer that wants it by `deadline`: the soonest
	/// [`Self::arrival`] past it
	pub(super) fn late(&self, deadline: Instant) -> Instant {
		let last = deadline.checked_sub(self.propagation / 2).unwrap_or(Instant::ZERO);
		last.saturating_add(Duration::from_nanos(1))
	}

	// PTO computed as described in RFC9002#6.2.1
	pub(super) fn pto_base(&self) -> Duration {
		self.get() + cmp::max(4 * self.var, TIMER_GRANULARITY)
	}

	/// The [`Self::pto_base`] a path validation waits three of (RFC 9000 section 8.2.4)
	///
	/// With no RTT sample, it is floored at what RFC 9002's 333 ms `kInitialRtt` gives: the lower
	/// configured initial RTT is there to hasten a lost first Initial's probe, not to give up on a
	/// slow new path sooner. A sampled path, such as one a NAT rebinding kept, is trusted.
	pub(super) fn validation_pto_base(&self) -> Duration {
		/// The probe timeout RFC 9002's 333 ms initial RTT gives: 333 ms plus four times its half
		const RFC_INITIAL_PTO: Duration = Duration::from_millis(999);
		match self.smoothed {
			Some(_) => self.pto_base(),
			None => self.pto_base().max(RFC_INITIAL_PTO),
		}
	}

	// Forced inline for `receive_evict_churn::streams[16]`: a per-packet leaf the one-path
	// route inlined as its only caller, which the many-path route's second call moves out of line
	#[inline(always)]
	pub(super) fn update(&mut self, ack_delay: Duration, rtt: Duration) {
		self.latest = rtt;
		// min_rtt ignores ack delay.
		self.min = cmp::min(self.min, self.latest);
		self.propagation = cmp::min(self.propagation, rtt.saturating_sub(ack_delay));
		// Based on RFC6298.
		if let Some(smoothed) = self.smoothed {
			let adjusted_rtt = if self.min + ack_delay <= self.latest {
				self.latest - ack_delay
			} else {
				self.latest
			};
			let var_sample = smoothed.abs_diff(adjusted_rtt);
			self.var = (3 * self.var + var_sample) / 4;
			self.smoothed = Some((7 * smoothed + adjusted_rtt) / 8);
		} else {
			self.smoothed = Some(self.latest);
			self.var = self.latest / 2;
			self.min = self.latest;
			self.propagation = rtt.saturating_sub(ack_delay);
		}
	}
}

#[derive(Default)]
pub(crate) struct PathResponses {
	pending: Vec<PathResponse>,
}

impl PathResponses {
	/// Queue the answer to a PATH_CHALLENGE received from `remote` while the current path is to
	/// `path`
	///
	/// RFC 9000 section 8.2.2 answers every challenge, and a peer validating a path may send
	/// several before we transmit, so each one on the current path is queued. Off it, each answer
	/// is padded to a full datagram toward an address not yet shown to receive, so only the newest
	/// per address is kept and a burst of challenges cannot multiply what goes back.
	///
	/// `heard` is the size of the packet that carried the challenge, which an answer off the path
	/// may be padded to three times of at most, as all that address is known to have sent
	/// (RFC 9000 section 8.2.2).
	#[expect(
		clippy::too_many_arguments,
		reason = "the response key and anti-amplification accounting stay explicit"
	)]
	pub(crate) fn push(
		&mut self,
		packet: u64,
		token: u64,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		path: SocketAddr,
		path_local_ip: Option<IpAddr>,
		heard: u64,
	) {
		/// Arbitrary permissive limit to prevent abuse
		const MAX_PATH_RESPONSES: usize = 16;
		let response = PathResponse {
			packet,
			token,
			remote,
			local_ip,
			heard,
		};
		let on_path = remote == path && same_local(local_ip, path_local_ip);
		if !on_path
			&& let Some(existing) = self
				.pending
				.iter_mut()
				.find(|x| x.remote == remote && x.local_ip == local_ip)
		{
			existing.heard = existing.heard.saturating_add(heard);
			if existing.packet <= packet {
				existing.packet = packet;
				existing.token = token;
			}
			return;
		}
		if self.pending.len() < MAX_PATH_RESPONSES {
			self.pending.push(response);
		} else {
			// We don't expect to ever hit this with well-behaved peers, so we don't bother dropping
			// older challenges.
			trace!("ignoring excessive PATH_CHALLENGE");
		}
	}

	/// Take the newest queued answer to a challenge from the first address other than `remote`
	/// that may still get one, dropping that address's other answers, with the size its datagram
	/// may be padded to
	///
	/// That is the smallest maximum datagram size for `validated`, the 4-tuple the path left after
	/// validating it, and otherwise three times the bytes of the packets that carried the
	/// challenges, all that address is known to have sent (RFC 9000 section 8.2.2). An address
	/// whose answers carry none of those bytes gets no answer, as no datagram fits that limit.
	/// Challenges queued while that address was the current path were all kept, so a migration
	/// before we transmit would otherwise send each as its own padded datagram.
	pub(crate) fn pop_off_path(
		&mut self,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		validated: Option<(SocketAddr, Option<IpAddr>)>,
	) -> Option<(u64, SocketAddr, Option<IpAddr>, u16)> {
		loop {
			let off = self
				.pending
				.iter()
				.find(|x| x.remote != remote || !same_local(x.local_ip, local_ip))?;
			let off_remote = off.remote;
			let off_local_ip = off.local_ip;
			let newest = self
				.pending
				.iter()
				.filter(|x| x.remote == off_remote && x.local_ip == off_local_ip)
				.max_by_key(|x| x.packet)?
				.token;
			let heard = self
				.pending
				.iter()
				.filter(|x| x.remote == off_remote && x.local_ip == off_local_ip)
				.fold(0u64, |sum, x| sum.saturating_add(x.heard));
			self.pending
				.retain(|x| x.remote != off_remote || x.local_ip != off_local_ip);
			let pad = match validated == Some((off_remote, off_local_ip)) {
				true => MIN_INITIAL_SIZE,
				false => {
					u16::try_from(heard.saturating_mul(3)).map_or(MIN_INITIAL_SIZE, |limit| limit.min(MIN_INITIAL_SIZE))
				}
			};
			if pad > 0 {
				return Some((newest, off_remote, off_local_ip, pad));
			}
			trace!(remote = %off_remote, "no anti-amplification credit left for an off-path PATH_RESPONSE");
		}
	}

	/// Drop the answers queued to `remote`, an address the path left before validating it: the
	/// bytes that came from there counted toward the path's own anti-amplification limit, which
	/// already spent them
	pub(crate) fn forget(&mut self, remote: SocketAddr, local_ip: Option<IpAddr>) {
		self.pending
			.retain(|x| x.remote != remote || !same_local(x.local_ip, local_ip));
	}

	/// Take the oldest queued answer to a challenge from `remote`
	pub(crate) fn pop_on_path(&mut self, remote: SocketAddr, local_ip: Option<IpAddr>) -> Option<u64> {
		let index = self
			.pending
			.iter()
			.position(|x| x.remote == remote && same_local(x.local_ip, local_ip))?;
		Some(self.pending.remove(index).token)
	}

	pub(crate) fn is_empty(&self) -> bool {
		self.pending.is_empty()
	}
}

#[derive(Copy, Clone)]
struct PathResponse {
	/// The packet number the corresponding PATH_CHALLENGE was received in
	packet: u64,
	token: u64,
	/// The address the corresponding PATH_CHALLENGE was received from
	remote: SocketAddr,
	local_ip: Option<IpAddr>,
	/// The bytes of the packets that carried challenges from `remote`
	heard: u64,
}

/// Summary statistics of packets that have been sent on a particular path, but which have not yet
/// been acked or deemed lost
pub(super) struct InFlight {
	/// Sum of the sizes of all sent packets considered "in flight" by congestion control
	///
	/// The size does not include IP or UDP overhead. Packets only containing ACK frames do not
	/// count towards this to ensure congestion control does not impede congestion feedback.
	pub(super) bytes: u64,
	/// Number of packets in flight containing frames other than ACK and PADDING
	///
	/// This can be 0 even when bytes is not 0 because PADDING frames cause a packet to be
	/// considered "in flight" by congestion control. However, if this is nonzero, bytes will always
	/// also be nonzero.
	pub(super) ack_eliciting: u64,
}

impl InFlight {
	fn new() -> Self {
		Self {
			bytes: 0,
			ack_eliciting: 0,
		}
	}

	fn insert(&mut self, packet: &SentPacket) {
		self.bytes += u64::from(packet.size);
		self.ack_eliciting += u64::from(packet.ack_eliciting);
	}

	/// Update counters to account for a packet becoming acknowledged, lost, or abandoned
	fn remove(&mut self, packet: &SentPacket) {
		self.bytes -= u64::from(packet.size);
		self.ack_eliciting -= u64::from(packet.ack_eliciting);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const PATH: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 443);
	const OTHER: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 4433);
	const THIRD: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 4434);

	/// The map stays in ID order whichever entry comes and goes, the inline first one included,
	/// and `after` steps through it from any ID, held or not.
	#[test]
	fn path_map_keeps_id_order() {
		let mut map = PathMap::new(PathId(3), 13);
		for id in [1, 5, 0, 4] {
			*map.insert(PathId(id), id) += 10;
		}
		let ids = |map: &PathMap<u32>| map.ids().map(|id| id.0).collect::<Vec<_>>();
		assert_eq!(ids(&map), [0, 1, 3, 4, 5]);
		assert_eq!(
			map.fold(Vec::new(), |mut v, &x| {
				v.push(x);
				v
			}),
			[10, 11, 13, 14, 15]
		);
		assert_eq!(map.after(PathId(1)), Some(PathId(3)));
		assert_eq!(map.after(PathId(2)), Some(PathId(3)));
		assert_eq!(map.after(PathId(5)), None);

		assert_eq!(map.remove(PathId(0)), Some(10));
		assert_eq!(map.remove(PathId(4)), Some(14));
		assert_eq!(map.remove(PathId(2)), None);
		assert_eq!(ids(&map), [1, 3, 5]);
		assert_eq!(map[PathId(1)], 11);
		assert_eq!(map.get(PathId(0)), None);
		assert_eq!(map.lowest(), PathId(1));

		assert_eq!(map.remove(PathId(1)), Some(11));
		assert_eq!(map.remove(PathId(5)), Some(15));
		assert_eq!(ids(&map), [3]);
		map.insert(PathId(7), 7);
		assert_eq!(ids(&map), [3, 7]);
	}

	/// Two challenges on the current path before we transmit, as ngtcp2 sends when validating a
	/// rebound client, are both answered, oldest first.
	#[test]
	fn answers_every_challenge_on_the_path() {
		let mut responses = PathResponses::default();
		responses.push(1, 0xa, PATH, None, PATH, None, 40);
		responses.push(2, 0xb, PATH, None, PATH, None, 40);
		assert_eq!(responses.pop_off_path(PATH, None, None), None);
		assert_eq!(responses.pop_on_path(PATH, None), Some(0xa));
		assert_eq!(responses.pop_on_path(PATH, None), Some(0xb));
		assert!(responses.is_empty());
	}

	/// Off the path, only the newest challenge per address is answered, however they arrive.
	#[test]
	fn answers_the_newest_challenge_off_the_path() {
		let mut responses = PathResponses::default();
		responses.push(2, 0xb, OTHER, None, PATH, None, 40);
		responses.push(1, 0xa, OTHER, None, PATH, None, 40);
		responses.push(3, 0xc, OTHER, None, PATH, None, 40);
		assert_eq!(responses.pop_on_path(PATH, None), None);
		assert_eq!(responses.pop_off_path(PATH, None, None), Some((0xc, OTHER, None, 360)));
		assert!(responses.is_empty());
	}

	/// A preferred-address challenge is off path even when the peer remote is unchanged.
	#[test]
	fn same_remote_different_local_is_off_path() {
		let preferred = Some(std::net::IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, 2)));
		let mut responses = PathResponses::default();
		responses.push(1, 0xa, PATH, preferred, PATH, Some(PATH.ip()), 40);
		assert_eq!(responses.pop_on_path(PATH, Some(PATH.ip())), None);
		assert_eq!(
			responses.pop_off_path(PATH, Some(PATH.ip()), None),
			Some((0xa, PATH, preferred, 120))
		);
	}

	/// Challenges queued on a path that is no longer current go out as one answer, the newest.
	#[test]
	fn answers_once_after_migrating() {
		let mut responses = PathResponses::default();
		responses.push(1, 0xa, PATH, None, PATH, None, 40);
		responses.push(2, 0xb, PATH, None, PATH, None, 40);
		responses.push(3, 0xc, OTHER, None, OTHER, None, 40);
		assert_eq!(responses.pop_off_path(OTHER, None, None), Some((0xb, PATH, None, 240)));
		assert_eq!(responses.pop_off_path(OTHER, None, None), None);
		assert_eq!(responses.pop_on_path(OTHER, None), Some(0xc));
		assert!(responses.is_empty());
	}

	/// Each kind drains whatever the other left queued ahead of it.
	#[test]
	fn drains_both_kinds_in_any_order() {
		let mut responses = PathResponses::default();
		responses.push(1, 0xa, PATH, None, PATH, None, 40);
		responses.push(2, 0xb, OTHER, None, PATH, None, 40);
		responses.push(3, 0xc, PATH, None, PATH, None, 40);
		assert_eq!(responses.pop_on_path(PATH, None), Some(0xa));
		assert_eq!(responses.pop_on_path(PATH, None), Some(0xc));
		assert_eq!(responses.pop_off_path(PATH, None, None), Some((0xb, OTHER, None, 120)));
		assert!(responses.is_empty());
	}

	/// An address whose answers carry no credit gets none, the next one still does, and the
	/// 4-tuple the path left validated is padded in full
	#[test]
	fn answers_off_the_path_only_with_credit() {
		let mut responses = PathResponses::default();
		responses.push(1, 0xa, OTHER, None, PATH, None, 0);
		responses.push(2, 0xb, THIRD, None, PATH, None, 40);
		assert_eq!(responses.pop_off_path(PATH, None, None), Some((0xb, THIRD, None, 120)));
		assert!(responses.is_empty());
		responses.push(3, 0xc, OTHER, None, PATH, None, 0);
		assert_eq!(
			responses.pop_off_path(PATH, None, Some((OTHER, None))),
			Some((0xc, OTHER, None, MIN_INITIAL_SIZE))
		);
		responses.push(4, 0xd, OTHER, None, OTHER, None, 40);
		responses.forget(OTHER, None);
		assert!(responses.is_empty());
	}

	/// A flood of challenges queues no more than the bound.
	#[test]
	fn bounds_the_queue() {
		let mut responses = PathResponses::default();
		for n in 0..100 {
			responses.push(n, n, PATH, None, PATH, None, 40);
		}
		let mut answered = 0;
		while responses.pop_on_path(PATH, None).is_some() {
			answered += 1;
		}
		assert_eq!(answered, 16);
	}
}

#[cfg(test)]
mod model;

#[cfg(kani)]
mod proofs;
