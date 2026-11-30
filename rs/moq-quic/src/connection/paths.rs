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
	spaces::{NumberSpace, PacketNumberFilter, SentPacket, Spaces},
	timer::{PathTimer, PathTimerTable},
};
use crate::{
	ConnectionId, Duration, Instant, TIMER_GRANULARITY, congestion, frame,
	packet::SpaceId,
	path::{Id as PathId, Local, Reason, State, Status},
	transport,
};

use qlog::events::{ExData, quic::RecoveryMetricsUpdated};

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

/// Description of a particular network path
pub(super) struct PathData {
	pub(super) remote: SocketAddr,
	pub(super) rtt: RttEstimator,
	/// Whether we're enabling ECN on outgoing packets
	pub(super) sending_ecn: bool,
	/// Congestion controller state
	pub(super) congestion: Box<dyn congestion::Controller>,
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
	/// Number of the first packet sent on this path
	///
	/// Used to determine whether a packet was sent on an earlier path. Insufficient to determine if
	/// a packet was sent on a later path.
	first_packet: Option<u64>,

	/// Snapshot of the qlog recovery metrics
	recovery_metrics: RecoveryMetrics,

	/// Tag uniquely identifying a path in a connection
	generation: u64,
}

/// Builds the configured congestion controller for a path starting now at `mtu`, randomized
/// from `seed`.
fn build_congestion(now: Instant, mtu: u16, seed: u64, config: &transport::Config) -> Box<dyn congestion::Controller> {
	config.congestion.clone().build(congestion::Init {
		now,
		mtu,
		rtt: config.initial_rtt,
		seed,
	})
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
		let mut mtud = config.mtu.as_ref().filter(|_| allow_mtud).map_or_else(
			|| MtuDiscovery::disabled(config.get_initial_mtu(), config.min_mtu),
			|mtud_config| MtuDiscovery::new(config.get_initial_mtu(), config.min_mtu, mtud_config.clone()),
		);
		// A migration's new path already knows the peer's limit, which binds with or without
		// discovery.
		if let Some(peer_max_udp_payload_size) = peer_max_udp_payload_size {
			mtud.on_peer_max_udp_payload_size_received(peer_max_udp_payload_size);
		}
		Self {
			remote,
			rtt: RttEstimator::new(config.initial_rtt),
			sending_ecn: true,
			// Sized for the MTU discovery starts at, which a known peer limit may have lowered
			congestion: build_congestion(now, mtud.current_mtu(), seed, config),
			challenge: None,
			validated: false,
			total_sent: 0,
			total_recvd: 0,
			mtud,
			first_packet_after_rtt_sample: None,
			in_flight: InFlight::new(),
			first_packet: None,
			recovery_metrics: RecoveryMetrics::default(),
			generation,
		}
	}

	pub(super) fn from_previous(remote: SocketAddr, prev: &Self, generation: u64) -> Self {
		Self {
			remote,
			rtt: prev.rtt,
			sending_ecn: true,
			congestion: prev.congestion.clone_box(),
			challenge: None,
			validated: false,
			total_sent: 0,
			total_recvd: 0,
			mtud: prev.mtud.fork(),
			first_packet_after_rtt_sample: prev.first_packet_after_rtt_sample,
			in_flight: InFlight::new(),
			first_packet: None,
			recovery_metrics: prev.recovery_metrics.clone(),
			generation,
		}
	}

	/// Resets RTT, congestion control, pacing and MTU states.
	///
	/// This is useful when it is known the underlying path has changed.
	#[cfg(test)]
	pub(super) fn reset(&mut self, now: Instant, seed: u64, config: &transport::Config) {
		self.rtt = RttEstimator::new(config.initial_rtt);
		self.mtud.reset(config.get_initial_mtu(), config.min_mtu);
		self.congestion = build_congestion(now, self.mtud.current_mtu(), seed, config);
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

	/// Account for transmission of `packet` with number `pn` in `space`
	pub(super) fn sent(&mut self, pn: u64, packet: SentPacket, space: &mut NumberSpace) {
		self.in_flight.insert(&packet);
		if self.first_packet.is_none() {
			self.first_packet = Some(pn);
		}
		if let Some(forgotten) = space.sent_packets.insert(pn, packet) {
			self.remove_in_flight(&forgotten);
		}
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

/// A path of the connection, numbered by its [`PathId`]: the packet number spaces, loss
/// recovery, and the 4-tuple it runs on
///
/// Without multipath, path 0 is the only one, and the connection runs exactly as RFC 9000 has it.
pub(super) struct Path {
	pub(super) id: PathId,
	/// The 4-tuple it runs on now
	pub(super) data: PathData,
	/// The 4-tuple before a migration and the CID it used, boxed since most paths never migrate
	pub(super) prev: Option<Box<(ConnectionId, PathData)>>,
	/// Its packet number spaces; only path 0 uses the Initial and Handshake ones
	pub(super) spaces: Spaces,
	/// Where it stands; see [`Lifecycle`]
	pub(super) lifecycle: Lifecycle,
	/// The local end it leaves from, or `None` for the socket's default
	pub(super) local: Option<Local>,
	/// The local IP address its packets arrive at, when the socket reports it, which ours leave
	/// from
	pub(super) local_ip: Option<IpAddr>,
	pub(super) timers: PathTimerTable,
	/// Identifies Data-space packet numbers to skip, so an ACK of one exposes an optimistic ACK
	pub(super) packet_number_filter: PacketNumberFilter,
	/// Responses to PATH_CHALLENGE frames received on it
	pub(super) responses: PathResponses,
	/// The number of times a PTO has been sent without receiving an ack.
	pub(super) pto_count: u32,
	/// Whether a packet from the peer has authenticated on it since its last ack-eliciting 1-RTT
	/// packet went out. Kept in event order: a packet handled and one sent in the same poll share
	/// an instant.
	pub(super) heard_since_sent: bool,
	/// A probe timed out with the peer unheard since the packet it probed for went out, so the
	/// path may have been down: the next packet heard brings the next probe forward.
	pub(super) probe_when_heard: bool,
	/// When the latest authenticated packet arrived on it
	pub(super) heard: Instant,
	/// The time we send next bundled ACK
	///
	/// The goal is to wait long enough for the peer to acknowledge our previous bundled ACK (see
	/// `next_bundled_ack_delay`). A packet-count threshold would over- or under-shoot this
	/// depending on how fast we happen to be sending, so a time threshold is used instead.
	pub(super) next_bundled_ack_time: Option<Instant>,
	/// Whether the most recently received packet had an ECN codepoint set
	pub(super) receiving_ecn: bool,
	/// Whether the last transmit on it ran out of data because there was no outgoing application
	/// data
	pub(super) app_limited: bool,
	/// Since when its congestion controller has held back data ready to send, and how
	pub(super) congestion_wait: Option<(Instant, CongestionLimit)>,
	/// Outgoing spin bit state
	pub(super) spin: bool,
	/// The keep-alive owes a PING-only probe that skips the congestion window and pacer
	pub(super) keep_alive_probe: bool,
	/// The packet numbers of the latest keep-alive probes, oldest first; the next one forgets the
	/// oldest, so a peer that never acknowledges leaves a bounded number in the sent history
	pub(super) keep_alive_probes_sent: VecDeque<u64>,
	/// How this end wants it used, and the sequence number of the status frame that says so
	pub(super) status: (Status, u64),
	/// Whether its state changed since [`Connection::poll_path_event`](super::Connection::poll_path_event)
	/// last reported it
	pub(super) unreported: bool,
	pub(super) stats: PathStats,
}

impl Path {
	#[inline]
	pub(super) fn new(id: PathId, data: PathData, now: Instant, packet_number_filter: PacketNumberFilter) -> Self {
		Self {
			id,
			data,
			prev: None,
			// Only path 0 runs the handshake
			spaces: Spaces::new(now, id == PathId::ZERO),
			lifecycle: Lifecycle::Open,
			local: None,
			local_ip: None,
			timers: PathTimerTable::default(),
			packet_number_filter,
			responses: PathResponses::default(),
			pto_count: 0,
			heard_since_sent: false,
			probe_when_heard: false,
			heard: now,
			next_bundled_ack_time: None,
			receiving_ecn: false,
			app_limited: false,
			congestion_wait: None,
			spin: false,
			keep_alive_probe: false,
			keep_alive_probes_sent: VecDeque::new(),
			status: (Status::Available, 0),
			unreported: false,
			stats: PathStats::default(),
		}
	}

	/// Whether it may still carry packets: open, and its address validated or validating
	pub(super) fn is_open(&self) -> bool {
		matches!(self.lifecycle, Lifecycle::Open)
	}

	/// Whether the peer answered since its last probe timeout, so it is alive as far as this end
	/// can tell
	pub(super) fn is_answering(&self) -> bool {
		self.pto_count == 0
	}

	/// Whether either end asked that it carry traffic only while no available path answers, given
	/// how the peer asked it be used
	pub(super) fn is_backup(&self, remote_status: Option<Status>) -> bool {
		self.status.0 == Status::Backup || remote_status == Some(Status::Backup)
	}

	/// Where it stands, as [`Connection::path_state`](super::Connection::path_state) reports it
	pub(super) fn state(&self) -> State {
		match self.lifecycle {
			Lifecycle::Abandoned { reason, .. } => State::Abandoned(reason),
			Lifecycle::Open if self.data.validated && self.data.challenge.is_none() => State::Live,
			Lifecycle::Open => State::Validating,
		}
	}

	/// The 4-tuple a packet sent on `generation` counts against: the previous one if it went
	/// there, otherwise the current one
	pub(super) fn sent_data(&mut self, generation: u64) -> &mut PathData {
		match self.prev.as_deref_mut() {
			Some((_, prev)) if prev.generation() == generation => prev,
			_ => &mut self.data,
		}
	}

	/// Update counters to account for a packet becoming acknowledged, lost, or abandoned
	pub(super) fn remove_in_flight(&mut self, packet: &SentPacket) {
		// Visit the 4-tuples from newest to oldest to find the one `packet` was sent on
		if !self.data.remove_in_flight(packet)
			&& let Some((_, prev)) = self.prev.as_deref_mut()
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
			.map(|packet| congestion::Acked {
				sent: info.time_sent,
				bytes: info.size,
				packet,
				received,
			})
	}

	/// Forget the losses in `space` that `ack` shows were not, returning whether that undoes this
	/// path's congestion response
	pub(super) fn spurious_loss(&mut self, ack: &frame::Ack, space: SpaceId) -> bool {
		let generation = self.data.generation();
		let space = &mut self.spaces[space];
		if space.lost_packets.is_empty() {
			return false;
		}

		let mut answered = false;
		for range in ack.iter() {
			let spurious_losses: Vec<u64> = space.lost_packets.range(range.clone()).map(|(pn, _info)| pn).collect();

			for pn in spurious_losses {
				// A late packet still carried its mark into the peer's counts
				let lost = space.lost_packets.remove(pn).expect("listed above");
				if lost.ecn_path.is_some_and(|path| path != generation) {
					space.on_prior_path_acked(ack.ecn);
				}
				answered |= lost.congestion_path == Some(generation);
			}
		}

		// Once this ACK covers every loss this path's controller answered, its response was
		// spurious. Losses it never heard, such as an ACK-only packet's, prove nothing: a late ACK
		// of one would undo an unrelated cut.
		answered
			&& !space
				.lost_packets
				.range(..)
				.any(|(_, lost)| lost.congestion_path == Some(generation))
	}

	/// Restart its keep-alive at `at`, or stop it for `None`; an abandoned path sends no more
	pub(super) fn reset_keep_alive(&mut self, at: Option<Instant>) {
		if !self.is_open() {
			return;
		}
		match at {
			Some(at) => self.timers.set(PathTimer::KeepAlive, at),
			None => self.timers.stop(PathTimer::KeepAlive),
		}
	}

	/// Forget the losses in `space` we reasonably think will never arrive late
	///
	/// The criterion is copied from `msquic`: two probe timeouts after the packet was sent.
	pub(super) fn drain_lost(&mut self, now: Instant, space: SpaceId) {
		let two_pto = 2 * self.data.rtt.pto_base();
		// Packets are sent, and so declared lost, in send-time order.
		let lost_packets = &mut self.spaces[space].lost_packets;
		while let Some((_, info)) = lost_packets.first()
			&& now.saturating_duration_since(info.time_sent) > two_pto
		{
			lost_packets.pop_first();
		}
	}

	/// Heard from the peer at its current address: a probe timeout that waited for that fires now
	pub(super) fn on_heard(&mut self, now: Instant, closed: bool) {
		self.heard_since_sent = true;
		if mem::take(&mut self.probe_when_heard)
			&& self.pto_count > 0
			&& self.data.in_flight.ack_eliciting > 0
			&& !closed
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
	pub(super) fn next_timeout(&self) -> Option<Instant> {
		self.timers.next_timeout()
	}

	/// Stop each of its timers
	pub(super) fn stop_timers(&mut self) {
		for timer in PathTimer::VALUES {
			self.timers.stop(timer);
		}
	}
}

/// The stage of a path's life, which RFC 10069 section 3 leaves to each end
#[derive(Debug, Clone, Copy)]
pub(super) enum Lifecycle {
	/// It may carry packets, once its address validates
	Open,
	/// One end sent PATH_ABANDON, so nothing more is sent on it; it stays only to acknowledge the
	/// peer's late packets, and is freed once both of these hold (section 3.4)
	Abandoned {
		reason: Reason,
		/// Whether the peer's own PATH_ABANDON arrived, which ours must answer if it came first
		answered: bool,
		/// Whether the discard timer ran out the wait for late packets
		waited: bool,
	},
}

/// A small map keyed by path ID, kept in ID order, never empty
///
/// It holds no more entries than the local path limit, so a scan beats hashing. The lowest ID's
/// entry sits inline: without multipath it is the only one, and the send and receive paths look
/// a path up dozens of times per packet, so finding it costs one comparison and no indirection.
/// A connection keeps an open path, and that path's connection IDs, for as long as it lives, so
/// neither of its maps ever empties.
#[derive(Debug)]
pub(super) struct PathMap<T> {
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

	/// The lowest ID held, which is the only one without multipath
	pub(super) fn lowest(&self) -> PathId {
		self.first.0
	}

	pub(super) fn contains(&self, id: PathId) -> bool {
		self.get(id).is_some()
	}

	/// Insert `value` for `id`, which must be absent
	pub(super) fn insert(&mut self, id: PathId, value: T) -> &mut T {
		debug_assert!(!self.contains(id), "{id} inserted twice");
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
		debug_assert!(!self.rest.is_empty(), "removing {id}, the last entry");
		if self.rest.is_empty() {
			return None;
		}
		let next = self.rest.remove(0);
		Some(mem::replace(&mut self.first, next).1)
	}

	fn entries(&self) -> impl Iterator<Item = &(PathId, T)> {
		std::iter::once(&self.first).chain(&self.rest)
	}

	pub(super) fn ids(&self) -> impl Iterator<Item = PathId> + '_ {
		self.entries().map(|(p, _)| *p)
	}

	pub(super) fn values(&self) -> impl Iterator<Item = &T> {
		self.entries().map(|(_, x)| x)
	}

	/// Fold every value, the inline one first, without the chained iterator `values` builds,
	/// which a connection on one path pays for on every packet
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

	pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
		std::iter::once(&mut self.first).chain(&mut self.rest).map(|(_, x)| x)
	}

	pub(super) fn len(&self) -> usize {
		1 + self.rest.len()
	}

	/// [`Self::split_mut`] of an `id` held, as indexing finds one
	#[inline]
	pub(super) fn split(&mut self, id: PathId) -> (&mut T, Others<'_, T>) {
		self.split_mut(id).unwrap_or_else(|| missing(id))
	}

	/// `id`'s value, borrowed apart from the others, so a step of one path's packet holds its
	/// path once and still reaches the rest
	#[inline]
	pub(super) fn split_mut(&mut self, id: PathId) -> Option<(&mut T, Others<'_, T>)> {
		if self.first.0 == id {
			return Some((
				&mut self.first.1,
				Others {
					first: None,
					before: &mut [],
					after: &mut self.rest,
				},
			));
		}
		let at = self.rest.iter().position(|(p, _)| *p == id)?;
		let (before, after) = self.rest.split_at_mut(at);
		let (held, after) = after.split_first_mut().expect("found above");
		Some((
			&mut held.1,
			Others {
				first: Some(&mut self.first),
				before,
				after,
			},
		))
	}
}

/// Every entry of a [`PathMap`] but the one [`PathMap::split_mut`] holds
pub(super) struct Others<'a, T> {
	first: Option<&'a mut (PathId, T)>,
	before: &'a mut [(PathId, T)],
	after: &'a mut [(PathId, T)],
}

impl<T> Others<'_, T> {
	pub(super) fn get(&self, id: PathId) -> Option<&T> {
		self.values_with_ids().find(|(p, _)| *p == id).map(|(_, x)| x)
	}

	fn values_with_ids(&self) -> impl Iterator<Item = (PathId, &T)> {
		self.first
			.as_deref()
			.into_iter()
			.chain(self.before.iter())
			.chain(self.after.iter())
			.map(|(p, x)| (*p, x))
	}

	/// Whether there are none: always without multipath
	#[inline]
	pub(super) fn is_empty(&self) -> bool {
		self.first.is_none() && self.before.is_empty() && self.after.is_empty()
	}

	pub(super) fn values(&self) -> impl Iterator<Item = &T> {
		self.values_with_ids().map(|(_, x)| x)
	}

	pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
		self.first
			.as_deref_mut()
			.into_iter()
			.chain(self.before.iter_mut())
			.chain(self.after.iter_mut())
			.map(|(_, x)| x)
	}

	/// Fold every value, without building an iterator when there are none
	#[inline]
	pub(super) fn fold<B>(&self, init: B, f: impl FnMut(B, &T) -> B) -> B {
		if self.is_empty() {
			return init;
		}
		self.values().fold(init, f)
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
fn missing(id: PathId) -> ! {
	panic!("no {id}")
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
}

impl RttEstimator {
	pub(super) fn new(initial_rtt: Duration) -> Self {
		Self {
			latest: initial_rtt,
			smoothed: None,
			var: initial_rtt / 2,
			min: initial_rtt,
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

	// PTO computed as described in RFC9002#6.2.1
	pub(super) fn pto_base(&self) -> Duration {
		self.get() + cmp::max(4 * self.var, TIMER_GRANULARITY)
	}

	pub(super) fn update(&mut self, ack_delay: Duration, rtt: Duration) {
		self.latest = rtt;
		// min_rtt ignores ack delay.
		self.min = cmp::min(self.min, self.latest);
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
	pub(crate) fn push(&mut self, packet: u64, token: u64, remote: SocketAddr, path: SocketAddr) {
		/// Arbitrary permissive limit to prevent abuse
		const MAX_PATH_RESPONSES: usize = 16;
		let response = PathResponse { packet, token, remote };
		if remote != path
			&& let Some(existing) = self.pending.iter_mut().find(|x| x.remote == remote)
		{
			if existing.packet <= packet {
				*existing = response;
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

	/// Take the newest queued answer to a challenge from the first address other than `remote`,
	/// dropping that address's other answers
	///
	/// Challenges queued while that address was the current path were all kept, so a migration
	/// before we transmit would otherwise send each as its own padded datagram.
	pub(crate) fn pop_off_path(&mut self, remote: SocketAddr) -> Option<(u64, SocketAddr)> {
		let off = self.pending.iter().find(|x| x.remote != remote)?.remote;
		let newest = self
			.pending
			.iter()
			.filter(|x| x.remote == off)
			.max_by_key(|x| x.packet)?
			.token;
		self.pending.retain(|x| x.remote != off);
		Some((newest, off))
	}

	/// Take the oldest queued answer to a challenge from `remote`
	pub(crate) fn pop_on_path(&mut self, remote: SocketAddr) -> Option<u64> {
		let index = self.pending.iter().position(|x| x.remote == remote)?;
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

	/// The map stays in ID order whichever entry comes and goes, the inline first one included.
	#[test]
	fn path_map_keeps_id_order() {
		let mut map = PathMap::new(PathId(3), 13);
		for id in [1, 5, 0, 4] {
			*map.insert(PathId(id), id) += 10;
		}
		let ids = |map: &PathMap<u32>| map.ids().map(|id| id.0).collect::<Vec<_>>();
		assert_eq!(ids(&map), [0, 1, 3, 4, 5]);
		assert_eq!(map.values().copied().collect::<Vec<_>>(), [10, 11, 13, 14, 15]);

		assert_eq!(map.remove(PathId(0)), Some(10));
		assert_eq!(map.remove(PathId(4)), Some(14));
		assert_eq!(map.remove(PathId(2)), None);
		assert_eq!(ids(&map), [1, 3, 5]);
		assert_eq!(map[PathId(1)], 11);
		assert_eq!(map.get(PathId(0)), None);

		assert_eq!(map.remove(PathId(1)), Some(11));
		assert_eq!(map.remove(PathId(5)), Some(15));
		assert_eq!((ids(&map), map.len()), (vec![3], 1));
		map.insert(PathId(7), 7);
		assert_eq!(ids(&map), [3, 7]);
	}

	/// Two challenges on the current path before we transmit, as ngtcp2 sends when validating a
	/// rebound client, are both answered, oldest first.
	#[test]
	fn answers_every_challenge_on_the_path() {
		let mut responses = PathResponses::default();
		responses.push(1, 0xa, PATH, PATH);
		responses.push(2, 0xb, PATH, PATH);
		assert_eq!(responses.pop_off_path(PATH), None);
		assert_eq!(responses.pop_on_path(PATH), Some(0xa));
		assert_eq!(responses.pop_on_path(PATH), Some(0xb));
		assert!(responses.is_empty());
	}

	/// Off the path, only the newest challenge per address is answered, however they arrive.
	#[test]
	fn answers_the_newest_challenge_off_the_path() {
		let mut responses = PathResponses::default();
		responses.push(2, 0xb, OTHER, PATH);
		responses.push(1, 0xa, OTHER, PATH);
		responses.push(3, 0xc, OTHER, PATH);
		assert_eq!(responses.pop_on_path(PATH), None);
		assert_eq!(responses.pop_off_path(PATH), Some((0xc, OTHER)));
		assert!(responses.is_empty());
	}

	/// Challenges queued on a path that is no longer current go out as one answer, the newest.
	#[test]
	fn answers_once_after_migrating() {
		let mut responses = PathResponses::default();
		responses.push(1, 0xa, PATH, PATH);
		responses.push(2, 0xb, PATH, PATH);
		responses.push(3, 0xc, OTHER, OTHER);
		assert_eq!(responses.pop_off_path(OTHER), Some((0xb, PATH)));
		assert_eq!(responses.pop_off_path(OTHER), None);
		assert_eq!(responses.pop_on_path(OTHER), Some(0xc));
		assert!(responses.is_empty());
	}

	/// Each kind drains whatever the other left queued ahead of it.
	#[test]
	fn drains_both_kinds_in_any_order() {
		let mut responses = PathResponses::default();
		responses.push(1, 0xa, PATH, PATH);
		responses.push(2, 0xb, OTHER, PATH);
		responses.push(3, 0xc, PATH, PATH);
		assert_eq!(responses.pop_on_path(PATH), Some(0xa));
		assert_eq!(responses.pop_on_path(PATH), Some(0xc));
		assert_eq!(responses.pop_off_path(PATH), Some((0xb, OTHER)));
		assert!(responses.is_empty());
	}

	/// A flood of challenges queues no more than the bound.
	#[test]
	fn bounds_the_queue() {
		let mut responses = PathResponses::default();
		for n in 0..100 {
			responses.push(n, n, PATH, PATH);
		}
		let mut answered = 0;
		while responses.pop_on_path(PATH).is_some() {
			answered += 1;
		}
		assert_eq!(answered, 16);
	}
}
