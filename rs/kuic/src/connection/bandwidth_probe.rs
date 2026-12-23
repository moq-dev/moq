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
//! A path whose round trip is shorter than the frame interval has acknowledged everything before
//! the next frame. A probe that went silent there would never deliver faster than the estimate for
//! long enough to raise it, so padded PINGs keep an attempt going until the next frame. They never
//! start one: an idle sender stays idle.
//!
//! An attempt that ends short of the target found the path's ceiling, and another would only
//! spend the same duplicates finding it again. So each miss in a row doubles how long the probe
//! sits out before retrying the target. The controller can withhold headroom longer, as BBR3
//! does after congestion. A miss shows within two rounds, as a round of duplicates that raised
//! nothing, while the controller's probe lasts several rounds more before it sees the plateau
//! itself, so an attempt stops there. A round that delivered faster than the estimate is no such
//! miss: BBR3 raises only once delivery outweighs a token bucket's burst, over several rounds on a
//! short path. Each raise restarts that count: an attempt that begins below the plateau, as once
//! BBR3 has aged an application-limited estimate, climbs back to it and then stalls rather than
//! filling the rest of the controller's probe.

use std::{ops::Bound, time::Duration};

use super::{Conn, Route, SentPacket, StreamsState, sent_packets::SentPackets};
use crate::{
	Instant, congestion,
	frame::{self, FrameStruct},
	packet::SpaceId,
	transport,
};

/// Whether `controller` paces its own probe cluster, which only a `lab` candidate (GoogCC) does
pub(super) fn paces_probe(controller: &dyn congestion::Controller) -> bool {
	#[cfg(feature = "lab")]
	return controller.paces_probe();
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
	controller.on_probe_target(std::num::NonZeroU64::new(bytes_per_second));
	#[cfg(not(feature = "lab"))]
	let _ = (controller, bytes_per_second);
}

/// How long the probe sits out after its first miss in a row, doubling with each further miss:
/// the longest BBR3 waits between its own probes
const BACKOFF: Duration = Duration::from_secs(3);
/// The longest the sender backs off before asking the controller for headroom again
const MAX_BACKOFF: Duration = Duration::from_secs(4);

/// A round outran the estimate by delivering more than this fraction of it extra: 1/16, a quarter
/// of BBR3's probing gain, so a full path's own jitter ends an attempt
const OUTRAN: u64 = 16;

/// The probe's state on a connection
pub(super) struct BandwidthProbe {
	/// The rate the caller asked to probe up to, in bytes per second; zero turns probing off
	target: u64,
	phase: Phase,
	/// Attempts in a row that missed the target
	misses: u32,
	/// Holds everything sent while probing to [`pace`] of `target`, which the controller's probing gain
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
	Probing(Attempt),
	Backoff {
		resume: Instant,
	},
	/// The first ACK of a paced flight can miss a raise measured by its tail.
	/// Stop sending immediately, but let that flight finish reporting progress.
	Pending {
		resume: Instant,
		estimate: u64,
		last: u64,
	},
}

/// Probing toward the target
struct Attempt {
	/// The highest bandwidth estimate since it began, in bytes per second
	estimate: u64,
	/// The packet number whose acknowledgment ends the round in progress
	round: u64,
	/// When that round began, and the bytes the path had delivered by then
	began: (Instant, u64),
	/// Rounds in a row acknowledged in full, since the attempt began or last raised the
	/// estimate, that delivered no faster than it
	flat: u32,
}

impl Attempt {
	/// An attempt from `estimate`, whose first round begins at `now`
	fn new(estimate: u64, rounds: Rounds, now: Instant) -> Self {
		Self {
			estimate,
			round: rounds.next,
			began: (now, rounds.delivered),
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
	/// The bytes the path has delivered
	delivered: u64,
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
		matches!(&self.phase, Phase::Probing(attempt) if acked.is_none_or(|pn| pn < attempt.round))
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
			Phase::Pending {
				resume,
				estimate: peak,
				last,
			} => {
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
			Phase::Probing(attempt) => {
				if estimate > attempt.estimate {
					*attempt = Attempt::new(estimate, rounds, now);
				} else if rounds.acked.is_some_and(|acked| acked >= attempt.round) {
					// BBR3 raises its estimate only once delivery outweighs a burst allowance, so
					// a round that outran the estimate is still making its case
					let (since, delivered) = attempt.began;
					let round = u128::from(rounds.delivered.saturating_sub(delivered)) * 1_000_000_000;
					let explained = u128::from(attempt.estimate + attempt.estimate / OUTRAN) * (now - since).as_nanos();
					// In a row: a round of a packet or two reads flat by rounding alone
					// Without an estimate there is none to outrun, nor to raise
					let outran = attempt.estimate > 0 && round > explained;
					attempt.flat = if outran { 0 } else { attempt.flat + 1 };
					attempt.round = rounds.next;
					attempt.began = (now, rounds.delivered);
				}
				if probing && attempt.flat < 2 {
					return true;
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
						estimate: attempt.estimate,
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
			Phase::Idle | Phase::Probing(_) => None,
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
			delivered: self.paths[path].data.delivery.delivered(),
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
		let inflight = if self.find_bandwidth_probe_source(path) {
			inflight
		} else if matches!(self.bandwidth_probe.phase, Phase::Probing(_))
			&& !paces_probe(&*self.paths[path].data.congestion)
		{
			// Padding fills a BDP, the bound less BBR3's probing gain of 5/4: it keeps the path busy
			// until the next frame without queuing ahead of it
			inflight * 4 / 5
		} else {
			return Ready::Idle;
		};
		// The packet that reaches the bound may cross it. Holding each one under it would leave a
		// flight of a few packets, as a small BDP has, most of a packet short of the bound, which
		// is the whole of the gain past BBR.bw the probe has to measure. A probe packet is also
		// often smaller than the segment, holding only the little a sparse sender has in flight.
		let data = &self.paths[path].data;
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
		let estimate = metrics.bandwidth_estimate.unwrap_or(0);
		let pace = pace(target, estimate);
		if !paces_probe(&*data.congestion)
			&& let Some(at) = self.bandwidth_probe.pacing.delay(pace, untracked + segment, mtu, now)
		{
			return Ready::Blocked(Some(at));
		}
		if matches!(self.bandwidth_probe.phase, Phase::Idle) {
			self.bandwidth_probe.phase = Phase::Probing(Attempt::new(estimate, rounds, now));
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
		let data = &self.paths[R::data_path(self)].data;
		let (mtu, estimate) = (data.current_mtu(), data.congestion.metrics().bandwidth_estimate);
		let probe = &mut self.bandwidth_probe;
		let pace = pace(probe.target, estimate.unwrap_or(0));
		probe.pacing.delay(pace, 0, mtu, now);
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

/// The rate a probe from `estimate` to `target` paces at, in bytes per second: the target, or BBR3's
/// probing gain over an estimate already within it
///
/// Paced at a target just above the estimate, a probe could not outrun the estimate, which is what
/// BBR3 takes to tell the path's rate from a burst, so that target would never be reached.
fn pace(target: u64, estimate: u64) -> u64 {
	target.max(estimate.saturating_add(estimate / 4))
}

/// A token bucket refilled at the rate a probe paces at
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
mod tests {
	use super::*;

	const RTT: Duration = Duration::from_millis(200);
	const TARGET: u64 = 500_000;
	/// The path's rate, short of the target
	const PATH: u64 = 375_000;
	const MS: Duration = Duration::from_millis(1);
	/// Packets sent each round
	const ROUND: u64 = 10;

	fn probe(now: Instant) -> BandwidthProbe {
		let mut probe = BandwidthProbe::new(&transport::Config::default(), now);
		probe.set_target(TARGET);
		probe
	}

	/// Packet numbers `n` rounds on: the first packet of this round acknowledged, the rest in
	/// flight
	fn round(n: u64) -> Rounds {
		Rounds {
			acked: (n > 0).then(|| n * ROUND),
			next: (n + 1) * ROUND,
			delivered: 0,
		}
	}

	/// Begin an attempt in round `n` at `now`, as the first probe packet does
	fn attempt(probe: &mut BandwidthProbe, n: u64, now: Instant, estimate: u64) {
		assert!(
			probe.judge(true, Some(estimate), round(n), now),
			"sitting out at {now:?}"
		);
		probe.phase = Phase::Probing(Attempt::new(estimate, round(n), now));
	}

	/// Miss two round trips after `now`, with an attempt whose duplicates raised nothing
	fn stall(probe: &mut BandwidthProbe, now: Instant) -> Instant {
		attempt(probe, 0, now, PATH);
		assert!(
			probe.judge(true, Some(PATH), round(1), now.saturating_add(RTT)),
			"stopped before a round of duplicates came back"
		);
		let missed = now.saturating_add(2 * RTT);
		assert!(
			!probe.judge(true, Some(PATH), round(2), missed),
			"kept filling a stalled attempt"
		);
		missed
	}

	#[test]
	fn late_raise_resumes_the_probe_without_counting_a_miss() {
		let now = Instant::now();
		let mut probe = probe(now);
		let missed = stall(&mut probe, now);
		let tail = Rounds {
			acked: Some(round(2).next - 1),
			..round(2)
		};
		assert!(probe.judge(true, Some(PATH + 1), tail, missed));
		assert_eq!(probe.poll_timeout(), None);
		let next = stall(&mut probe, missed);
		assert_eq!(probe.poll_timeout(), Some(next.saturating_add(BACKOFF)));
	}

	#[test]
	fn only_outstanding_feedback_can_resume_the_same_probe() {
		for (probing, acked) in [(true, round(2).next - 1), (false, 2 * ROUND)] {
			let now = Instant::now();
			let mut probe = probe(now);
			let missed = stall(&mut probe, now);
			let feedback = Rounds {
				acked: Some(acked),
				..round(2)
			};
			assert!(!probe.judge(probing, Some(PATH), feedback, missed));
			assert!(!probe.judge(true, Some(PATH + 1), round(3), missed));
		}
	}

	#[test]
	fn fully_acked_stall_keeps_its_backoff() {
		let now = Instant::now();
		let mut probe = probe(now);
		attempt(&mut probe, 0, now, PATH);
		assert!(probe.judge(true, Some(PATH), round(1), now));
		let all = Rounds {
			acked: Some(round(2).next - 1),
			..round(2)
		};
		assert!(!probe.judge(true, Some(PATH), all, now));
		assert!(!probe.judge(true, Some(PATH + 1), round(3), now));
	}

	/// Each miss in a row sits out longer, up to the bound
	#[test]
	fn backs_off_each_miss() {
		let mut now = Instant::now();
		let mut probe = probe(now);
		for backoff in [BACKOFF, MAX_BACKOFF, MAX_BACKOFF] {
			now = stall(&mut probe, now);
			assert!(!probe.judge(
				true,
				Some(PATH),
				round(2),
				now.saturating_add(backoff).saturating_sub(MS)
			));
			now = now.saturating_add(backoff);
		}
	}

	/// Asking again before the instant the probe's pacing named, with nothing sent, names it
	/// again, however little time passed: a driver's timer armed for it stays put
	#[test]
	fn pacing_keeps_its_release() {
		let start = Instant::now();
		let mtu = 1200;
		// A byte every 1.6 µs, asked again every 700 ns
		let rate = 625_000;
		let mut bucket = Bucket::full(u64::from(mtu), start);
		assert_eq!(bucket.delay(rate, u64::from(mtu), mtu, start), None);
		bucket.on_transmit(mtu);
		let release = bucket
			.delay(rate, u64::from(mtu), mtu, start)
			.expect("an empty bucket waits");
		let mut now = start;
		while now < release {
			assert_eq!(
				bucket.delay(rate, u64::from(mtu), mtu, now),
				Some(release),
				"at {now:?}"
			);
			now = now.saturating_add(Duration::from_nanos(700));
		}
		assert_eq!(bucket.delay(rate, u64::from(mtu), mtu, release), None);
	}

	/// Sitting out names when it ends, so a connection with nothing else due is woken to
	/// probe again then
	#[test]
	fn sitting_out_wakes_when_it_ends() {
		let start = Instant::now();
		let mut probe = probe(start);
		assert_eq!(probe.poll_timeout(), None);
		let missed = stall(&mut probe, start);
		let resume = missed.saturating_add(BACKOFF);
		assert_eq!(probe.poll_timeout(), Some(resume));

		probe.handle_timeout(resume.saturating_sub(MS));
		assert_eq!(probe.poll_timeout(), Some(resume), "cleared early");
		probe.handle_timeout(resume);
		assert_eq!(probe.poll_timeout(), None, "still due once handled");
		assert!(probe.judge(true, Some(PATH), round(2), resume));
	}

	/// A probe holds to its target, unless that is within the probing gain of the estimate
	#[test]
	fn paces_past_only_a_target_near_the_estimate() {
		for (estimate, expected) in [(0, 1000), (800, 1000), (900, 1125), (999, 1248)] {
			assert_eq!(pace(1000, estimate), expected, "from {estimate}");
		}
	}

	/// A round that delivered faster than the estimate is no stall, however long BBR3 waits for
	/// proof, and one no faster than the path's jitter is
	#[test]
	fn round_that_outran_the_estimate_is_not_a_stall() {
		for (gain, stalls) in [(1.0, true), (1.05, true), (1.25, false)] {
			let now = Instant::now();
			let mut probe = probe(now);
			attempt(&mut probe, 0, now, PATH);
			let per_round = (PATH as f64 * RTT.as_secs_f64() * gain) as u64;
			let kept = (1..=4u32).all(|n| {
				let rounds = Rounds {
					delivered: u64::from(n) * per_round,
					..round(n.into())
				};
				probe.judge(true, Some(PATH), rounds, now.saturating_add(n * RTT))
			});
			assert_eq!(kept, !stalls, "at {gain} times the estimate");
		}
	}

	/// A round that takes many round trips, as the controller's pacing or the peer's ACK delay
	/// spreads it out, is still judged whole
	#[test]
	fn slow_round_is_not_a_stall() {
		let now = Instant::now();
		let mut probe = probe(now);
		attempt(&mut probe, 0, now, PATH);
		let late = now.saturating_add(10 * RTT);
		assert!(probe.judge(true, Some(PATH), round(0), late));
		assert!(probe.judge(true, Some(PATH), round(1), late));
		assert!(
			probe.judge(true, Some(PATH + 1), round(1), late.saturating_add(RTT)),
			"a raise in the second round"
		);
		assert!(probe.judge(true, Some(PATH + 1), round(2), late.saturating_add(RTT)));
	}

	/// An attempt that raises the estimate goes on until the controller's probe ends, which misses
	/// if it is still short of the target
	#[test]
	fn rising_attempt_misses_at_its_end() {
		let now = Instant::now();
		let mut probe = probe(now);
		attempt(&mut probe, 0, now, PATH);
		let later = now.saturating_add(4 * RTT);
		assert!(probe.judge(true, Some(PATH + 1), round(4), later));
		assert!(!probe.judge(false, Some(PATH + 1), round(4), later));
		assert!(!probe.judge(
			true,
			Some(PATH + 1),
			round(5),
			later.saturating_add(BACKOFF).saturating_sub(MS)
		));
		assert!(probe.judge(true, Some(PATH + 1), round(5), later.saturating_add(BACKOFF)));
	}

	/// An attempt that begins below the plateau stalls two rounds after it climbs back, rather
	/// than going on until the controller's probe ends; dipping and recovering to the plateau
	/// is not a raise
	#[test]
	fn climbing_back_stalls_at_the_plateau() {
		let now = Instant::now();
		let mut probe = probe(now);
		attempt(&mut probe, 0, now, PATH / 2);
		assert!(probe.judge(true, Some(PATH), round(1), now.saturating_add(RTT)));
		assert!(
			probe.judge(true, Some(PATH * 3 / 4), round(2), now.saturating_add(2 * RTT)),
			"stalled before a round of duplicates came back"
		);
		assert!(
			!probe.judge(true, Some(PATH), round(3), now.saturating_add(3 * RTT)),
			"kept filling once the estimate stopped rising"
		);
	}

	/// Reaching the target, or the caller changing it, retries the target at once
	#[test]
	fn reach_or_new_target_resets() {
		let mut now = Instant::now();
		let mut probe = probe(now);
		now = stall(&mut probe, now);
		now = stall(&mut probe, now.saturating_add(BACKOFF));

		// The estimate reached the target, then aged below it
		assert!(!probe.judge(true, Some(TARGET), round(2), now));
		now = stall(&mut probe, now);
		assert!(
			probe.judge(true, Some(PATH), round(2), now.saturating_add(BACKOFF)),
			"the misses before still count"
		);

		now = stall(&mut probe, now.saturating_add(BACKOFF));
		probe.set_target(TARGET);
		assert!(
			!probe.judge(true, Some(PATH), round(2), now),
			"the same target retried at once"
		);
		probe.set_target(2 * TARGET);
		assert!(probe.judge(true, Some(PATH), round(2), now));
	}
}
