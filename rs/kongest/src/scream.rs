//! SCReAMv2's delay-based congestion control, ported from draft-ietf-ccwg-rfc8298bis-screamv2-03.
//! <https://www.ietf.org/archive/id/draft-ietf-ccwg-rfc8298bis-screamv2-03.html>
//!
//! A candidate under test, compiled only with the `lab` test-support feature: no session can
//! select it until the realtime bake-off picks it.
//!
//! A reference window caps the bytes in flight. It grows with every byte acknowledged, and shrinks
//! on loss, on classic ECN-CE, and on a nondecreasing average queue delay above half the target, in
//! proportion to how far past it is ("virtual L4S" marking). The queue delay is each packet's
//! one-way delay above the lowest seen recently, from the peer's receive timestamps
//! (draft-ietf-quic-receive-ts), so ACK-path delay never reads as a queue and the peer's unknown
//! clock basis cancels out.
//!
//! Only the queue-delay target path is ported. The L4S path waits on ECN being measured between
//! publishers and relays, and the competing-flow compensation that raises the target is left out:
//! the controller keeps the queue near empty and accepts a smaller share beside loss-based flows.
//! Checked against Ericsson's BSD-licensed reference, `ScreamV2Tx.cpp` in
//! <https://github.com/EricssonResearch/scream/blob/eef9e3672347a2f8bcdbfe2015cf42f4a20fe825/code/ScreamV2Tx.cpp>.

use std::sync::Arc;

use crate::pacer::{Pacer, Rate};
use crate::{Ack, Ce, Controller, Delivery, Factory, Init, Loss, Metrics, Packet, Sent};
use crate::{Duration, Instant};

/// equivalent to MIN_REF_WND: the smallest reference window, in bytes
const MIN_REF_WND: f64 = 3000.0;

/// equivalent to BYTES_IN_FLIGHT_HEAD_ROOM: how far past the most bytes recently in flight the
/// reference window may grow, so an application-limited sender's window tracks what it sends
const BYTES_IN_FLIGHT_HEAD_ROOM: f64 = 1.5;

/// equivalent to BETA_LOSS: the reference window's scale on a loss event
const BETA_LOSS: f64 = 0.7;

/// equivalent to BETA_ECN: the reference window's scale on a classic ECN-CE event
const BETA_ECN: f64 = 0.8;

/// equivalent to POST_CONGESTION_DELAY_RTT: how many round trips after congestion the window
/// grows only additively
const POST_CONGESTION_DELAY_RTTS: f64 = 100.0;

/// equivalent to MUL_INCREASE_FACTOR: the multiplicative part of the window's growth per round
/// trip, as a fraction of the window
const MUL_INCREASE_FACTOR: f64 = 0.02;

/// equivalent to VIRTUAL_RTT: the update cadence on long paths and the RTT below which growth slows
const VIRTUAL_RTT: Duration = Duration::from_millis(25);

/// equivalent to QDELAY_AVG_G: the gain of the slow-attack, fast-decay queue delay average
const QDELAY_AVG_G: f64 = 1.0 / 4.0;

/// Section 4.2.1.4 filters queue delay in seconds over two different time scales.
const QDELAY_SHORT_AVG_G: f64 = 1.0 / 5.0;
const QDELAY_LONG_AVG_G: f64 = 1.0 / 50.0;
const LATENCY_DIFF_MARGIN_1: f64 = 0.001;
const LATENCY_DIFF_MARGIN_2: f64 = 0.010;
const LATENCY_DIFF_UP_GAIN: f64 = 20.0;
const LATENCY_DIFF_DOWN_GAIN: f64 = 2.0;
const REF_WND_I_UPDATE_MAX_HOLD_RTTS: u32 = 50;

/// equivalent to REF_WND_OVERHEAD_MIN: how far bytes in flight may exceed the reference window
/// once the queue delay varies widely
const REF_WND_OVERHEAD_MIN: f64 = 1.5;

/// equivalent to REF_WND_OVERHEAD_MAX: how far bytes in flight may exceed the reference window on
/// a steady path, so a large frame leaves without waiting on the window
const REF_WND_OVERHEAD_MAX: f64 = 3.0;

/// equivalent to RATE_PACE_MIN: the lowest pacing rate, 50 kbit/s, in bytes per second
const RATE_PACE_MIN: f64 = 50_000.0 / 8.0;

/// equivalent to PACKET_PACING_HEADROOM: how far past the target bitrate packets are paced
const PACKET_PACING_HEADROOM: f64 = 1.5;

/// equivalent to PACKET_OVERHEAD: bytes of packetization each packet adds to the media
const PACKET_OVERHEAD: f64 = 20.0;

/// How long one window of the base delay's history spans, as LEDBAT's minute-long windows do
/// over its ten-minute history, shortened as the reference implementation's are.
/// <https://www.rfc-editor.org/rfc/rfc6817#section-3.4.2>
const BASE_INTERVAL: Duration = Duration::from_secs(10);

/// How many [`BASE_INTERVAL`] windows the base delay is the lowest of
///
/// The receiver's clock drifts against the sender's by tens of parts per million, which a base
/// delay held too long reads as a queue that never drains. A hundred seconds holds that to a few
/// milliseconds, against the target's tens.
const BASE_HISTORY: usize = 10;

/// Configuration for the [`Scream`] congestion controller
#[derive(Debug, Clone)]
pub struct Config {
    qdelay_target: Duration,
    reduce_jitter: bool,
}

impl Config {
    /// The queue delay the controller holds below: it backs off from half of it, harder the
    /// closer the averaged delay comes to it.
    ///
    /// Equivalent to QDELAY_TARGET_LO. Defaults to 60ms.
    pub fn qdelay_target(&mut self, value: Duration) -> &mut Self {
        self.qdelay_target = value;
        self
    }

    /// Whether the window grows more slowly and runs closer to the reference window while the
    /// queue delay varies, as on a path with scheduling jitter.
    ///
    /// Equivalent to REDUCE_JITTER. Defaults to off.
    pub fn reduce_jitter(&mut self, value: bool) -> &mut Self {
        self.reduce_jitter = value;
        self
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            qdelay_target: Duration::from_millis(60),
            reduce_jitter: false,
        }
    }
}

impl Factory for Config {
    fn build(self: Arc<Self>, init: Init) -> Box<dyn Controller> {
        Box::new(Scream::new(self, init))
    }
}

/// SCReAMv2's delay-based congestion control, which keeps the bottleneck queue near empty
///
/// Needs the peer's receive timestamps: without them it sees no queue and backs off only on loss.
#[derive(Debug, Clone)]
pub struct Scream {
    config: Arc<Config>,
    /// equivalent to MSS: the path's datagram size
    mss: f64,
    /// When the controller was built, which every packet's send time is counted from, as the
    /// peer counts its receive times from a basis of its own
    epoch: Instant,
    /// equivalent to s_rtt: the transport's smoothed RTT
    srtt: Duration,

    /// equivalent to ref_wnd, in bytes
    ref_wnd: f64,
    /// equivalent to ref_wnd_i: the reference window when congestion last began, in bytes
    ref_wnd_i: f64,
    /// Lowest window since the inflection was set, before additive recovery
    ref_wnd_lowest: f64,
    /// The first congestion event always sets the inflection
    ref_wnd_i_update_time: Option<Instant>,
    /// equivalent to bytes_newly_acked
    bytes_newly_acked: u64,
    /// equivalent to max_bytes_in_flight: the most in flight this round trip
    max_bytes_in_flight: u64,
    /// equivalent to max_bytes_in_flight_prev: the most in flight the round trip before
    max_bytes_in_flight_prev: u64,
    /// When the current round trip of [`Self::max_bytes_in_flight`] began
    round_start: Instant,
    /// When the window was last updated
    last_update: Instant,

    /// The lowest forward delay recently seen, which the queue delay is measured above
    base: BaseDelay,
    /// equivalent to qdelay: the latest queue delay sample
    qdelay: Duration,
    /// equivalent to qdelay_avg
    qdelay_avg: Duration,
    /// equivalent to last_update_qdelay_avg_time
    last_qdelay_avg_update: Instant,
    /// Average at the previous window update, including updates between reactions
    qdelay_avg_prev: Duration,
    /// Short and long queue delay averages in seconds for optional jitter filtering
    qdelay_short_avg: f64,
    qdelay_long_avg: f64,
    /// One minus latency_diff_avg, the fraction of growth and headroom to retain
    ref_wnd_delay_scale: f64,

    /// Loss of a packet sent since the last reaction, not yet reacted to
    loss_detected: bool,
    /// ECN-CE on a packet sent since the last reaction, not yet reacted to
    ce_detected: bool,
    /// equivalent to last_congestion_detected_time
    last_congestion_detected: Option<Instant>,
    /// equivalent to last_reaction_to_congestion_time
    last_reaction: Option<Instant>,

    /// equivalent to target_bitrate, in bytes per second
    target_rate: f64,
    /// Whether an application-limited sender may resend in-flight data to raise the window
    probing: bool,
    pacer: Pacer,
}

impl Scream {
    fn new(config: Arc<Config>, init: Init) -> Self {
        let mut scream = Self {
            mss: f64::from(init.mtu),
            epoch: init.now,
            srtt: init.rtt,
            ref_wnd: MIN_REF_WND,
            ref_wnd_i: 1.0,
            ref_wnd_lowest: MIN_REF_WND,
            ref_wnd_i_update_time: None,
            bytes_newly_acked: 0,
            max_bytes_in_flight: 0,
            max_bytes_in_flight_prev: 0,
            round_start: init.now,
            last_update: init.now,
            base: BaseDelay::new(init.now),
            qdelay: Duration::ZERO,
            qdelay_avg: Duration::ZERO,
            last_qdelay_avg_update: init.now,
            qdelay_avg_prev: Duration::ZERO,
            qdelay_short_avg: 0.0,
            qdelay_long_avg: 0.0,
            ref_wnd_delay_scale: 1.0,
            loss_detected: false,
            ce_detected: false,
            last_congestion_detected: None,
            last_reaction: None,
            target_rate: 0.0,
            probing: false,
            pacer: Pacer::new(
                init.rtt,
                (MIN_REF_WND as u64).max(2 * u64::from(init.mtu)),
                init.mtu,
                init.now,
            ),
            config,
        };
        scream.update_target_rate();
        scream
    }

    /// The bytes per second the media should be encoded at
    fn target_rate(&self) -> u64 {
        self.target_rate as u64
    }

    /// equivalent to the Media Rate Control's target_bitrate, without the media queue terms a
    /// transport cannot see.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-rfc8298bis-screamv2-03.html#section-4.4>
    fn update_target_rate(&mut self) {
        let ratio = (self.mss / self.ref_wnd).min(1.0);
        let mut scale = 1.0 - (ratio - 0.1).clamp(0.0, 0.2);
        scale *= self.mss / (self.mss + PACKET_OVERHEAD);
        scale /= 1.2;
        self.target_rate = scale * self.ref_wnd / self.srtt.as_secs_f64().max(1e-6);
    }

    /// The pacing rate, in bytes per second.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-rfc8298bis-screamv2-03.html#section-4.3.2>
    fn pacing_rate(&self) -> u64 {
        (self.target_rate.max(RATE_PACE_MIN) * PACKET_PACING_HEADROOM) as u64
    }

    /// The forward delay of a packet sent at `sent` and received at `received` on the peer's
    /// clock, in nanoseconds, offset by the peer's unknown basis
    fn forward_delay(&self, sent: Instant, received: Duration) -> i64 {
        let sent = sent.saturating_duration_since(self.epoch);
        nanos(received) - nanos(sent)
    }

    /// equivalent to the qdelay_avg and ref_wnd_delay_scale updates, once per
    /// min(VIRTUAL_RTT, s_rtt).
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-rfc8298bis-screamv2-03.html#section-4.2.1.4>
    fn update_qdelay_avg(&mut self, now: Instant) {
        if now.saturating_duration_since(self.last_qdelay_avg_update) < self.interval() {
            return;
        }
        self.last_qdelay_avg_update = now;
        self.qdelay_avg = match self.qdelay < self.qdelay_avg {
            true => self.qdelay,
            false => self
                .qdelay
                .mul_f64(QDELAY_AVG_G)
                .saturating_add(self.qdelay_avg.mul_f64(1.0 - QDELAY_AVG_G)),
        };

        if self.config.reduce_jitter {
            let delay = self.qdelay.as_secs_f64();
            self.qdelay_short_avg += (delay - self.qdelay_short_avg) * QDELAY_SHORT_AVG_G;
            if self.last_reaction.is_none() {
                // Startup growth is not evidence of scheduling jitter.
                self.qdelay_long_avg = self.qdelay_short_avg;
                return;
            }
            self.qdelay_long_avg += (delay - self.qdelay_long_avg) * QDELAY_LONG_AVG_G;
            let diff = (self.qdelay_short_avg - self.qdelay_long_avg - LATENCY_DIFF_MARGIN_1)
                .clamp(-LATENCY_DIFF_MARGIN_1, LATENCY_DIFF_MARGIN_1);
            let gain = if diff > 0.0 {
                LATENCY_DIFF_UP_GAIN
                    * (self.qdelay_avg.as_secs_f64() / LATENCY_DIFF_MARGIN_2).min(1.0)
            } else {
                LATENCY_DIFF_DOWN_GAIN
            };
            self.ref_wnd_delay_scale = (self.ref_wnd_delay_scale - gain * diff).clamp(0.0, 1.0);
        }
    }

    /// Window growth and delay sampling can run more often than congestion reactions.
    fn interval(&self) -> Duration {
        Ord::min(VIRTUAL_RTT, self.srtt)
    }

    /// Updates the reference window if one is due, or at once on loss or ECN-CE: the reduction,
    /// then the increase, then the target rate.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-rfc8298bis-screamv2-03.html#section-4.2.2>
    fn update(&mut self, now: Instant) {
        let congested = self.loss_detected || self.ce_detected;
        if !congested && now.saturating_duration_since(self.last_update) < self.interval() {
            return;
        }
        self.last_update = now;
        self.reduce(now);
        self.increase(now);
        self.update_target_rate();
        self.bytes_newly_acked = 0;
    }

    /// Compute scl_t after reduction so even a small backoff slows growth near the new
    /// inflection. Only above it does rising latency further restrict recovery.
    fn scl(&self) -> f64 {
        let distance = (self.ref_wnd - self.ref_wnd_i) / self.ref_wnd_i * 8.0;
        let mut scl = distance * distance;
        if distance > 0.0 && scl < 1.0 {
            scl *= self.ref_wnd_delay_scale;
        }
        scl.clamp(0.2, 1.0)
    }

    /// equivalent to the Reference Window Reduction.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-rfc8298bis-screamv2-03.html#section-4.2.2.1>
    fn reduce(&mut self, now: Instant) {
        if self.loss_detected || self.ce_detected {
            self.last_congestion_detected = Some(now);
        }
        let draining = self.qdelay_avg < self.qdelay_avg_prev;
        self.qdelay_avg_prev = self.qdelay_avg;
        let due = self
            .last_reaction
            .is_none_or(|last| now.saturating_duration_since(last) >= self.srtt);
        if !due {
            return;
        }

        let target = self.config.qdelay_target.as_secs_f64();
        let qdelay_avg = self.qdelay_avg.as_secs_f64();
        let scale = if self.loss_detected {
            BETA_LOSS
        } else if self.ce_detected {
            BETA_ECN
        } else if !draining && qdelay_avg > target / 2.0 {
            // Averaged, so a delay spike from a link-layer retransmission or a handover is not
            // read as a queue
            let alpha = ((qdelay_avg - target / 2.0) / (target / 2.0)).clamp(0.0, 1.0);
            1.0 - alpha / 2.0
        } else {
            return;
        };
        self.loss_detected = false;
        self.ce_detected = false;
        self.last_congestion_detected = Some(now);

        // A little additive growth between reductions must not ratchet the inflection down.
        let recovered =
            self.ref_wnd > (self.ref_wnd_lowest + self.mss).max(self.ref_wnd_lowest * 1.05);
        if recovered
            || self.ref_wnd_i_update_time.is_none_or(|last| {
                now.saturating_duration_since(last)
                    > self.srtt.saturating_mul(REF_WND_I_UPDATE_MAX_HOLD_RTTS)
            })
        {
            self.ref_wnd_i = self.ref_wnd;
            self.ref_wnd_i_update_time = Some(now);
            self.ref_wnd_lowest = self.ref_wnd;
        }
        self.ref_wnd = (self.ref_wnd * scale).max(MIN_REF_WND);
        self.ref_wnd_lowest = self.ref_wnd_lowest.min(self.ref_wnd);
        self.last_reaction = Some(now);
    }

    /// equivalent to the Reference Window Increase.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-rfc8298bis-screamv2-03.html#section-4.2.2.2>
    fn increase(&mut self, now: Instant) {
        let srtt = self.srtt.as_secs_f64();
        let virtual_rtt = VIRTUAL_RTT.as_secs_f64();
        let post_congestion = self.last_congestion_detected.map_or(1.0, |last| {
            let since = now.saturating_duration_since(last).as_secs_f64();
            (since / (POST_CONGESTION_DELAY_RTTS * srtt.max(virtual_rtt))).clamp(0.0, 1.0)
        });
        let mut increment = self.bytes_newly_acked as f64 * (self.mss / self.ref_wnd).min(1.0);
        increment /= 4.0 - 3.0 * self.ref_wnd_delay_scale;
        increment *= (srtt / virtual_rtt).min(1.0);
        increment *= self.scl();
        increment *= 1.0
            + MUL_INCREASE_FACTOR * self.ref_wnd / self.mss
                * post_congestion
                * self.ref_wnd_delay_scale;

        // Grows only while enough is in flight: an application-limited sender's window stays
        // within reach of what it sends, so it has little to give back on congestion
        let in_flight = Ord::max(self.max_bytes_in_flight, self.max_bytes_in_flight_prev) as f64;
        let max_allowed = self.mss + in_flight * BYTES_IN_FLIGHT_HEAD_ROOM;
        if self.ref_wnd + increment <= max_allowed && increment > 0.0 {
            self.ref_wnd += increment;
        }
    }
}

impl Controller for Scream {
    fn name(&self) -> &'static str {
        "scream"
    }

    fn on_sent(&mut self, sent: Sent, _packet: &mut Packet) {
        self.pacer.on_transmit(sent.bytes);
        self.max_bytes_in_flight = Ord::max(self.max_bytes_in_flight, sent.in_flight);
    }

    fn on_ack(&mut self, ack: Ack<'_>, _delivery: &mut Delivery) {
        let now = ack.now;
        self.srtt = ack.rtt;
        if now.saturating_duration_since(self.round_start) >= self.srtt {
            self.max_bytes_in_flight_prev = self.max_bytes_in_flight;
            self.max_bytes_in_flight = ack.in_flight;
            self.round_start = now;
        }

        // One sample per ACK: the least delayed of its packets, which a link that delivers in
        // bursts, as a cellular scheduler's grants do, delayed least past its queue
        let mut sample = None;
        for acked in ack.packets {
            self.bytes_newly_acked += u64::from(acked.bytes);
            if let Some(received) = acked.received {
                let delay = self.forward_delay(acked.sent, received);
                self.base.update(now, delay);
                sample = Some(Ord::min(sample.unwrap_or(i64::MAX), delay));
            }
        }
        if let Some(delay) = sample {
            let qdelay = delay.saturating_sub(self.base.get());
            self.qdelay = Duration::from_nanos(qdelay.max(0) as u64);
        }
        self.update_qdelay_avg(now);
        self.update(now);

        // An application-limited sender may fill in for the media it lacks while no queue is
        // building, so the window grows to what the path carries
        let target = self.config.qdelay_target;
        self.probing = self.qdelay_avg < target / 4
            && self
                .last_reaction
                .is_none_or(|last| now.saturating_duration_since(last) > self.srtt);
    }

    fn on_loss(&mut self, loss: Loss<'_>, _delivery: &Delivery) {
        if loss.persistent {
            self.ref_wnd = MIN_REF_WND;
            self.ref_wnd_lowest = MIN_REF_WND;
            self.last_congestion_detected = Some(loss.now);
            self.last_reaction = Some(loss.now);
            self.loss_detected = false;
            self.update_target_rate();
            return;
        }
        // A packet sent before the last reaction was lost to the congestion it already answered
        let newest = loss.packets.iter().map(|lost| lost.sent).max();
        if newest.is_some_and(|sent| self.last_reaction.is_none_or(|last| sent > last)) {
            self.loss_detected = true;
            self.update(loss.now);
        }
    }

    // The draft's increase leaves out CE-marked bytes. [`Ce`] carries no count of them, so they
    // count here: classic ECN grows the window additively after its reaction, at most an MSS a
    // round trip, so they cost a fraction of an MSS against the 20% backoff. The L4S path, which
    // grows through marks every round trip, would need the count.
    fn on_ce(&mut self, ce: Ce) {
        if self.last_reaction.is_none_or(|last| ce.sent > last) {
            self.ce_detected = true;
            self.update(ce.now);
        }
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mss = f64::from(new_mtu);
    }

    fn window(&self) -> u64 {
        let overhead = REF_WND_OVERHEAD_MIN
            + (REF_WND_OVERHEAD_MAX - REF_WND_OVERHEAD_MIN) * self.ref_wnd_delay_scale;
        // At least two datagrams of the path: the draft's 3000-byte minimum, sized for 1200 to
        // 1500-byte packets, would block every send of a larger one
        ((self.ref_wnd * overhead) as u64).max(2 * self.mss as u64)
    }

    fn pace(&mut self, now: Instant, bytes: u64) -> Option<Instant> {
        let rate = Rate {
            window: self.window(),
            pacing_rate: Some(self.pacing_rate()),
        };
        self.pacer
            .delay(self.srtt, bytes, self.mss as u16, now, rate)
    }

    fn metrics(&self) -> Metrics {
        Metrics {
            congestion_window: self.window(),
            ssthresh: None,
            pacing_rate: Some(self.pacing_rate()),
            bandwidth_estimate: Some(self.target_rate()),
            probe_inflight: self.probing.then(|| self.window()),
        }
    }

    fn probes(&self) -> bool {
        true
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }
}

/// The lowest forward delay over the last [`BASE_HISTORY`] windows of [`BASE_INTERVAL`], as
/// LEDBAT keeps its base delay.
/// <https://www.rfc-editor.org/rfc/rfc6817#section-3.4.2>
#[derive(Debug, Clone)]
struct BaseDelay {
    /// The lowest of each finished window, the newest last, in nanoseconds
    history: [i64; BASE_HISTORY],
    /// The lowest of the window in progress
    current: i64,
    /// When the window in progress began
    since: Instant,
}

impl BaseDelay {
    fn new(now: Instant) -> Self {
        Self {
            history: [i64::MAX; BASE_HISTORY],
            current: i64::MAX,
            since: now,
        }
    }

    fn update(&mut self, now: Instant, delay: i64) {
        // Every window that ended since the last sample, which a quiet spell leaves empty, so a
        // minimum from before it ages out as it would have without the gap
        let ended = now.saturating_duration_since(self.since).as_nanos() / BASE_INTERVAL.as_nanos();
        if ended > 0 {
            match usize::try_from(ended) {
                Ok(ended) if ended <= BASE_HISTORY => {
                    self.history.rotate_left(ended);
                    self.history[BASE_HISTORY - ended..].fill(i64::MAX);
                    self.history[BASE_HISTORY - ended] = self.current;
                }
                _ => self.history.fill(i64::MAX),
            }
            self.current = i64::MAX;
            self.since = now;
        }
        self.current = Ord::min(self.current, delay);
    }

    fn get(&self) -> i64 {
        self.history.iter().copied().fold(self.current, Ord::min)
    }
}

/// A duration in nanoseconds, saturating past the 292 years an `i64` holds
fn nanos(duration: Duration) -> i64 {
    i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod test;
