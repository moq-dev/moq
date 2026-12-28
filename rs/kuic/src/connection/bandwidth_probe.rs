//! Resending in-flight STREAM data so an application-limited sender can probe for bandwidth.
//!
//! Congestion controllers stop learning once the application sends less than the path carries:
//! BBR3 only raises its estimate from an application-limited sample above the current one. So a
//! session that wants more than it sends, to resume a stopped rendition, would never find out
//! the path has room. While the controller probes, this fills the pacing headroom it opens with
//! duplicates of STREAM data already in flight, up to the session's target, so the probe's
//! samples measure the path. A controller that paces its own probe cluster, as GoogCC does, gets
//! it filled at its pace instead, since it reads the cluster at the rate it was sent. A duplicate
//! needs no wire change, and repairs a loss of its original. It is never retransmitted, and a
//! reset stream's data is never sent again, so a probe never sends past a group's expiry.
//!
//! An attempt that stalls short of the target found the path's ceiling, and another would only
//! spend the same duplicates finding it again. So each miss in a row doubles how long the probe
//! sits out before retrying the target. The controller can withhold headroom longer, as BBR3
//! does after congestion. A miss shows within two rounds, as a round of duplicates that raised
//! nothing, while the controller's probe lasts several rounds more before it sees the plateau
//! itself, so an attempt stops there. Each raise restarts that count: an attempt that begins
//! below the plateau, as once BBR3 has aged an application-limited estimate, climbs back to it
//! and then stalls rather than filling the rest of the controller's probe.
//! The controller can also withdraw headroom mid-climb. If the estimate grew by a quarter
//! and is still at a fresh peak, leave the next attempt to the controller without a backoff.

use std::{ops::Bound, time::Duration};

use super::{Conn, Route, SentPacket, StreamsState, sent_packets::SentPackets};
use crate::{
	Instant, congestion,
	frame::{self, FrameStruct},
	packet::SpaceId,
	transport,
};

/// Whether `controller` paces its own probe cluster, which only a `lab` candidate (GoogCC) does
pub(super) fn paces_probe(controller: &mut dyn congestion::Controller) -> bool {
	#[cfg(feature = "lab")]
	return controller.probe_clusters().is_some();
	#[cfg(not(feature = "lab"))]
	{
		let _ = controller;
		false
	}
}

/// Report the session's probe target to `controller`, which only a `lab` candidate (GoogCC) aims
/// its probes at
pub(super) fn report_target(controller: &mut dyn congestion::Controller, bytes_per_second: u64) {
	#[cfg(feature = "lab")]
	if let Some(clusters) = controller.probe_clusters() {
		clusters.set_target(std::num::NonZeroU64::new(bytes_per_second));
	}
	#[cfg(not(feature = "lab"))]
	let _ = (controller, bytes_per_second);
}

/// How long the probe sits out after its first miss in a row, doubling with each further miss:
/// the longest BBR3 waits between its own probes
const BACKOFF: Duration = Duration::from_secs(3);
/// The longest the sender backs off before asking the controller for headroom again
const MAX_BACKOFF: Duration = Duration::from_secs(4);

/// The probe's state on a connection
pub(super) struct BandwidthProbe {
	/// The rate the caller asked to probe up to, in bytes per second; zero turns probing off
	target: u64,
	phase: Phase,
	/// Attempts in a row that stalled or made too little progress
	misses: u32,
	/// Holds everything sent while probing to `target`, which the controller's probing gain
	/// alone may reach past, unless the controller paces its own probe ([`paces_probe`])
	pacing: Bucket,
	/// The packet number to resume taking in-flight data from, so the duplicates spread over the
	/// whole flight, oldest first
	cursor: u64,
	/// Every packet below this holds nothing left to resend
	///
	/// A stream's reset, its stop, and an acknowledgment are all final, so a packet found with
	/// nothing to resend never has any again, and each packet is searched past once.
	floor: u64,
}

enum Phase {
	Idle,
	Probing {
		/// The estimate at the first duplicate, in bytes per second
		start: u64,
		/// The highest estimate since then
		peak: u64,
		/// The packet number whose acknowledgment ends the round in progress
		round: u64,
		/// Rounds acknowledged in full since the attempt began or last raised the estimate
		flat: u32,
	},
	Backoff {
		resume: Instant,
	},
	/// The first ACK of a paced flight can miss a raise measured by its tail.
	/// Stop sending immediately, but let that flight finish reporting progress.
	Pending {
		resume: Instant,
		peak: u64,
		last: u64,
	},
}

impl Phase {
	/// An attempt from `estimate`, whose first round ends once packet `next` is acknowledged
	fn probing(estimate: u64, next: u64) -> Self {
		Self::Probing {
			start: estimate,
			peak: estimate,
			round: next,
			flat: 0,
		}
	}
}

/// Where the connection's packet numbers stand, to count an attempt's rounds
#[derive(Clone, Copy)]
struct Rounds {
	/// The largest packet number acknowledged
	acked: Option<u64>,
	/// The packet number sent next
	next: u64,
}

/// Whether a probe packet may be sent now
pub(super) enum Ready {
	/// Not probing, or nothing in flight to resend: the application is all that limits the
	/// sender
	Idle,
	/// Held back by the target, or once an attempt has begun by the inflight the controller
	/// allows a probe, which limit the sender as pacing does; a held-back pace ends at the
	/// instant given
	Blocked(Option<Instant>),
	/// Send one
	Send,
}

impl BandwidthProbe {
	pub(super) fn new(config: &transport::Config, now: Instant) -> Self {
		let mtu = u64::from(config.get_initial_mtu());
		Self {
			target: 0,
			phase: Phase::Idle,
			misses: 0,
			// One packet of credit, resized to the target on first use
			pacing: Bucket::full(mtu, now),
			cursor: 0,
			floor: 0,
		}
	}

	/// The rate the caller asked to probe up to, in bytes per second; zero when probing is off
	pub(super) fn target(&self) -> u64 {
		self.target
	}

	/// Keep feedback dense through the probe round, including media sent between
	/// duplicates. A busy sender may never try another duplicate to end the attempt.
	pub(super) fn sampling(&self, acked: Option<u64>) -> bool {
		matches!(self.phase, Phase::Probing { round, .. } if acked.is_none_or(|pn| pn < round))
	}

	/// Probe up to `bytes_per_second`, retrying a changed target at once
	pub(super) fn set_target(&mut self, bytes_per_second: u64) {
		if bytes_per_second != self.target {
			self.target = bytes_per_second;
			self.restart();
		}
	}

	/// Judge the attempt in progress by `estimate`, returning whether the probe may fill the
	/// controller's probe now
	///
	/// An attempt stalls once two rounds are acknowledged without a raise: the round in flight
	/// at the last raise, then one sent at the inflight it allowed. Counted in packets rather
	/// than round trips, so a round the controller's pacing spreads out, or the peer's ACK delay
	/// holds back, is still judged whole.
	fn judge(&mut self, probing: bool, estimate: Option<u64>, rounds: Rounds, now: Instant) -> bool {
		let estimate = estimate.unwrap_or(0);
		if estimate >= self.target {
			self.restart();
			return false;
		}
		self.handle_timeout(now);
		match &mut self.phase {
			Phase::Idle => probing,
			Phase::Backoff { .. } => false,
			Phase::Pending { resume, peak, last } => {
				// A single ACK may cover the tail and later media together.
				if probing && estimate > *peak {
					self.misses = self.misses.saturating_sub(1);
					self.phase = Phase::Idle;
					return true;
				}
				if !probing || rounds.acked.is_some_and(|acked| acked >= *last) {
					self.phase = Phase::Backoff { resume: *resume };
				}
				false
			}
			Phase::Probing {
				start,
				peak,
				round,
				flat,
			} => {
				if estimate > *peak {
					*peak = estimate;
					*round = rounds.next;
					*flat = 0;
				} else if rounds.acked.is_some_and(|acked| acked >= *round) {
					*round = rounds.next;
					*flat += 1;
				}
				if probing && *flat < 2 {
					return true;
				}
				// ProbeBW_UP can end while delivery is still climbing. Require BBR's
				// full-bandwidth growth (draft-ietf-ccwg-bbr-07 §5.3.1.2) across the
				// attempt and a peak this round. Even one flat round can mean we
				// merely climbed back to the same ceiling after the estimate aged.
				if *flat == 0 && estimate == *peak && *start > 0 && estimate.saturating_sub(*start) >= start.div_ceil(4)
				{
					self.restart();
					return false;
				}
				self.misses = self.misses.saturating_add(1);
				let backoff = BACKOFF.saturating_mul(2u32.saturating_pow(self.misses - 1));
				let resume = now.saturating_add(backoff.min(MAX_BACKOFF));
				self.phase = if probing
					&& let Some(last) = rounds.next.checked_sub(1)
					&& rounds.acked.is_some_and(|acked| acked < last)
				{
					Phase::Pending {
						resume,
						peak: *peak,
						last,
					}
				} else {
					Phase::Backoff { resume }
				};
				false
			}
		}
	}

	/// Start over on a path that now carries data, keeping the target
	///
	/// What the probe kept counts packet numbers and estimates of the path it left, which number
	/// and estimate apart from the new one's (RFC 10069 numbers each path's packets on its own).
	pub(super) fn move_path(&mut self) {
		self.restart();
		self.cursor = 0;
		self.floor = 0;
		self.pacing.credit = u128::from(self.pacing.capacity) * CREDIT_PER_BYTE;
	}

	/// Start a fresh attempt, keeping the target, as when another controller takes over: what
	/// the probe judged was the old one's estimate, which the new one starts over from
	pub(super) fn restart(&mut self) {
		self.phase = Phase::Idle;
		self.misses = 0;
	}

	/// When the probe ends sitting out after a miss, which may find it free to probe again
	pub(super) fn poll_timeout(&self) -> Option<Instant> {
		match self.phase {
			Phase::Backoff { resume } | Phase::Pending { resume, .. } => Some(resume),
			Phase::Idle | Phase::Probing { .. } => None,
		}
	}

	/// Stop sitting out once [`Self::poll_timeout`] passed
	pub(super) fn handle_timeout(&mut self, now: Instant) {
		if self.poll_timeout().is_some_and(|resume| resume <= now) {
			self.phase = Phase::Idle;
		}
	}

	/// Count a packet of `size` bytes in flight against the target
	pub(super) fn on_transmit(&mut self, size: u16) {
		self.pacing.on_transmit(size);
	}

	/// Fill the packet in `buf` up to `max_size` with STREAM frames resending the data in flight
	/// in `packets`, taking whole packets' frames from the cursor on and wrapping around once
	pub(super) fn write(
		&mut self,
		packets: &SentPackets,
		streams: &StreamsState,
		buf: &mut Vec<u8>,
		max_size: usize,
	) -> frame::StreamMetaVec {
		let mut written = frame::StreamMetaVec::new();
		for (pn, packet) in sources(packets, self.floor, self.cursor) {
			if buf.len() + frame::Stream::SIZE_BOUND >= max_size {
				break;
			}
			streams.write_duplicates(buf, max_size, &packet.stream_frames, &mut written);
			self.cursor = pn + 1;
		}
		written
	}
}

impl<R: Route> Conn<R> {
	/// Whether a packet of up to `segment` bytes resending in-flight data may go now, after the
	/// `untracked` bytes already built but not yet in flight, on `path`
	pub(super) fn bandwidth_probe_ready(&mut self, now: Instant, path: R::Path, untracked: u64, segment: u64) -> Ready {
		let target = self.bandwidth_probe.target;
		if target == 0
			|| !self.state.is_established()
			|| self.spaces.data.crypto.is_none()
			|| self.paths[path].data.challenge.is_some()
		{
			return Ready::Idle;
		}
		let metrics = self.paths[path].data.congestion.metrics();
		let probing = metrics.probe_inflight.is_some();
		let space = &self.paths[path].spaces[SpaceId::Data];
		let rounds = Rounds {
			acked: space.largest_acked_packet,
			next: space.next_packet_number,
		};
		if !self
			.bandwidth_probe
			.judge(probing, metrics.bandwidth_estimate, rounds, now)
		{
			return Ready::Idle;
		}
		let Some(inflight) = metrics.probe_inflight else {
			return Ready::Idle;
		};
		if !self.find_bandwidth_probe_source(path) {
			return Ready::Idle;
		}
		// The packet that reaches the bound may cross it. Holding each one under it would leave a
		// flight of a few packets, as a small BDP has, most of a packet short of the bound, which
		// is the whole of the gain past BBR.bw the probe has to measure. A probe packet is also
		// often smaller than the segment, holding only the little a sparse sender has in flight.
		let data = &mut self.paths[path].data;
		if data.in_flight.bytes + untracked >= inflight {
			// Before the first duplicate, media alone past the bound, as when another flow's queue
			// inflates the round trip over BBR.min_rtt, is all the sender has: taking its samples
			// as the path's would age BBR3's model down to the media
			if matches!(self.bandwidth_probe.phase, Phase::Idle) {
				return Ready::Idle;
			}
			return Ready::Blocked(None);
		}
		// A controller that paces its own probe cluster reads it at the rate it was sent, so the
		// target would cap the reading; the cluster's size bounds the duplicates instead
		let mtu = data.current_mtu();
		if !paces_probe(&mut *data.congestion)
			&& let Some(at) = self.bandwidth_probe.pacing.delay(target, untracked + segment, mtu, now)
		{
			return Ready::Blocked(Some(at));
		}
		let estimate = metrics.bandwidth_estimate.unwrap_or(0);
		if matches!(self.bandwidth_probe.phase, Phase::Idle) {
			self.bandwidth_probe.phase = Phase::probing(estimate, rounds.next);
		}
		Ready::Send
	}

	/// Move the cursor to the next in-flight packet on `path` holding STREAM data to resend,
	/// returning whether there is one
	fn find_bandwidth_probe_source(&mut self, path: R::Path) -> bool {
		let space = &self.paths[path].spaces[SpaceId::Data];
		let probe = &mut self.bandwidth_probe;
		let found = sources(&space.sent_packets, probe.floor, probe.cursor).find(|(_, packet)| {
			packet
				.stream_frames
				.iter()
				.any(|frame| self.streams.can_duplicate(frame))
		});
		match found {
			Some((pn, _)) => probe.cursor = pn,
			None => {
				// Not past the next packet number: a packet being built has one but isn't
				// tracked yet
				if let Some(last) = space.sent_packets.last() {
					probe.floor = last + 1;
				}
				probe.cursor = probe.floor;
			}
		}
		found.is_some()
	}

	#[cfg(test)]
	pub(crate) fn app_limited(&self) -> bool {
		self.paths[R::data_path(self)].app_limited
	}

	/// Sit the probe out until `until`, as a missed attempt does
	#[cfg(test)]
	pub(crate) fn sit_out_bandwidth_probe(&mut self, until: Instant) {
		self.bandwidth_probe.phase = Phase::Backoff { resume: until };
	}

	/// The bytes the probe may send now, its credit earned up to `now` as it would be
	#[cfg(test)]
	pub(crate) fn bandwidth_probe_credit(&mut self, now: Instant) -> u64 {
		let mtu = self.paths[R::data_path(self)].data.current_mtu();
		let probe = &mut self.bandwidth_probe;
		probe.pacing.delay(probe.target, 0, mtu, now);
		probe.pacing.tokens()
	}

	#[cfg(test)]
	pub(crate) fn bandwidth_probes_in_flight(&self) -> impl Iterator<Item = (Instant, crate::StreamId)> + '_ {
		self.paths[R::data_path(self)].spaces[SpaceId::Data]
			.sent_packets
			.range(..)
			.filter(|(_, packet)| packet.bandwidth_probe)
			.flat_map(|(_, packet)| packet.stream_frames.iter().map(|frame| (packet.time_sent, frame.id)))
	}
}

/// A token bucket refilled at the probe's target
///
/// Paces as `kongest`'s pacer does on a controller's rate, which a controller owns and so
/// cannot pace to a target of the transport's. Its credit carries fractions of a byte as
/// `kongest::Pacer` (the payload pacer) does.
struct Bucket {
	/// The most credit held, in bytes, sized to the rate so bursts stay short
	capacity: u64,
	/// What may be sent now, in billionths of a byte, so a refill keeps the fraction of a byte
	/// it earned: asking again before the instant [`Self::delay`] named names it again
	credit: u128,
	/// When `credit` was last refilled
	prev: Instant,
}

/// Units of [`Bucket::credit`] in a byte, which a rate in bytes per second earns each nanosecond
const CREDIT_PER_BYTE: u128 = 1_000_000_000;

impl Bucket {
	fn full(capacity: u64, now: Instant) -> Self {
		Self {
			capacity,
			credit: u128::from(capacity) * CREDIT_PER_BYTE,
			prev: now,
		}
	}

	fn on_transmit(&mut self, size: u16) {
		self.credit = self.credit.saturating_sub(u128::from(size) * CREDIT_PER_BYTE);
	}

	/// The whole bytes that may be sent now
	#[cfg(test)]
	fn tokens(&self) -> u64 {
		u64::try_from(self.credit / CREDIT_PER_BYTE).unwrap_or(u64::MAX)
	}

	/// When `bytes` may be sent at `rate` bytes per second: `None` for now
	fn delay(&mut self, rate: u64, bytes: u64, mtu: u16, now: Instant) -> Option<Instant> {
		let rate = rate.max(1);
		self.capacity = burst_capacity(rate, mtu);
		let held = u128::from(self.capacity) * CREDIT_PER_BYTE;

		let elapsed = now.saturating_duration_since(self.prev);
		self.prev = self.prev.max(now);
		self.credit = self
			.credit
			.saturating_add(u128::from(rate).saturating_mul(elapsed.as_nanos()))
			.min(held);

		// A packet larger than the whole bucket still leaves once the bucket is full
		let needed = u128::from(bytes).saturating_mul(CREDIT_PER_BYTE).min(held);
		let short = needed.checked_sub(self.credit).filter(|&short| short > 0)?;
		// Rounded up, so the wait earns the whole shortfall rather than re-arming at `now`
		let nanos = short.div_ceil(u128::from(rate));
		Some(now.saturating_add(Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))))
	}
}

/// The credit a bucket refilled at `rate` holds: 2ms of it, kept between 10 and 256 packets
/// while that is no more than 10ms of it, and never under one packet
fn burst_capacity(rate: u64, mtu: u16) -> u64 {
	let mtu = u64::from(mtu);
	let bytes_in = |ms: u128| (u128::from(rate) * ms / 1000) as u64;
	Ord::min(Ord::max(bytes_in(10), mtu), bytes_in(2).clamp(10 * mtu, 256 * mtu))
}

/// In-flight packets from `floor` on holding STREAM data sent once, from `cursor` on and then
/// from the oldest
fn sources(packets: &SentPackets, floor: u64, cursor: u64) -> impl Iterator<Item = (u64, &SentPacket)> {
	packets
		.range((Bound::Included(cursor), Bound::Unbounded))
		.chain(packets.range((Bound::Included(floor), Bound::Excluded(cursor))))
		.filter(|(_, packet)| !packet.bandwidth_probe && packet.size != 0 && !packet.stream_frames.is_empty())
}

#[cfg(test)]
mod tests;
