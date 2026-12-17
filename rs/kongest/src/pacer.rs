//! Pacing of packet transmissions.

mod bucket;
pub(crate) mod payload;

use kio::clock::Instant;
use std::time::Duration;

/// A simple token-bucket pacer
///
/// The pacer's capacity is derived on a fraction of the congestion window
/// which can be sent in regular intervals
/// Once the bucket is empty, further transmission is blocked.
/// The bucket refills at a rate slightly faster
/// than one congestion window per RTT, as recommended in
/// <https://tools.ietf.org/html/draft-ietf-quic-recovery-34#section-7.7>
#[derive(Debug, Clone)]
pub(crate) struct Pacer {
    capacity: u64,
    /// Inputs [`Self::capacity`] was derived from, or `None` if it was derived from a pacing rate
    last_window_inputs: Option<WindowInputs>,
    tokens: u64,
    /// Bytes sent past the available credit, repaid before earning new tokens.
    /// The transport checks a datagram while the previous packet is still being built,
    /// so one packet can leave beyond the burst budget.
    debt: u64,
    refill: Refill,
}

/// A refill at one speed since `since`, which credits whole bytes and carries the fraction of
/// the next.
///
/// The release instant it names is measured from `since`, not from when the pacer is asked,
/// so asking again before it, with the same inputs and nothing sent, names the same instant.
#[derive(Debug, Clone, Copy)]
struct Refill {
    since: Instant,
    /// `None` until the pacer is first asked, which credits the time since at its speed
    speed: Option<Speed>,
    /// Bytes earned since `since`, including any a full bucket could not hold
    credited: u64,
}

/// `bytes` earned every `nanos` nanoseconds, both nonzero
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Speed {
    bytes: u128,
    nanos: u128,
}

impl Speed {
    /// Whole bytes earned in `elapsed`
    fn earned(self, elapsed: Duration) -> u64 {
        u64::try_from(elapsed.as_nanos().saturating_mul(self.bytes) / self.nanos)
            .unwrap_or(u64::MAX)
    }

    /// The time `bytes` take to earn, rounded up so the wait earns them all
    fn until(self, bytes: u64) -> Duration {
        let nanos = u128::from(bytes)
            .saturating_mul(self.nanos)
            .div_ceil(self.bytes);
        Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    }
}

/// Inputs a window-derived [`Pacer::capacity`] was calculated from
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
struct WindowInputs {
    /// Congestion window in bytes
    window: u64,
    /// MTU of the path in bytes
    mtu: u16,
}

impl Pacer {
    /// Obtains a new [`Pacer`].
    pub(crate) fn new(smoothed_rtt: Duration, window: u64, mtu: u16, now: Instant) -> Self {
        let capacity = optimal_capacity(smoothed_rtt, window, mtu);
        Self {
            capacity,
            last_window_inputs: Some(WindowInputs { window, mtu }),
            tokens: capacity,
            debt: 0,
            refill: Refill {
                since: now,
                speed: None,
                credited: 0,
            },
        }
    }

    /// Record that a packet has been transmitted.
    pub(crate) fn on_transmit(&mut self, packet_length: u16) {
        (self.tokens, self.debt) =
            bucket::spend(self.capacity, self.tokens, self.debt, packet_length);
    }

    /// Repays overshoot before adding earned credit to the burst budget.
    fn credit(&mut self, earned: u64) {
        (self.tokens, self.debt) = bucket::refill(self.capacity, self.tokens, self.debt, earned);
    }

    /// Credit what the refill earned by `now`, then go on at `speed`.
    ///
    /// A new speed starts a new refill at `now`, as does a full bucket, which earns nothing
    /// however long it sits; both drop less than a byte.
    fn earn(&mut self, now: Instant, speed: Speed) {
        let refill = &mut self.refill;
        let total = refill
            .speed
            .unwrap_or(speed)
            .earned(now.saturating_duration_since(refill.since));
        let earned = total.saturating_sub(refill.credited);
        refill.credited = refill.credited.max(total);
        self.credit(earned);
        if self.tokens == self.capacity || self.refill.speed != Some(speed) {
            // Never back over time already credited, as an out-of-order `now` would
            self.refill = Refill {
                since: now.max(self.refill.since),
                speed: Some(speed),
                credited: 0,
            };
        }
    }

    /// When the bucket holds `level` bytes, debt repaid, at the `speed` it last earned at,
    /// measured from the refill's start
    fn release(&self, level: u64, speed: Speed) -> Instant {
        let short = level.saturating_sub(self.tokens).saturating_add(self.debt);
        self.refill
            .since
            .saturating_add(speed.until(self.refill.credited.saturating_add(short)))
    }

    /// Return how long we need to wait before sending `bytes_to_send`
    ///
    /// If we can send a packet right away, this returns `None`. Otherwise, returns the instant
    /// to ask again, which asking again sooner leaves unchanged while the inputs hold and
    /// nothing is sent.
    ///
    /// The 5/4 ratio used here comes from the suggestion that N = 1.25 in the draft IETF RFC for
    /// QUIC.
    /// `rate` is the controller output the bucket refills at; see [`Rate`].
    pub(crate) fn delay(
        &mut self,
        smoothed_rtt: Duration,
        bytes_to_send: u64,
        mtu: u16,
        now: Instant,
        rate: Rate,
    ) -> Option<Instant> {
        let window = rate.window;
        debug_assert_ne!(
            window, 0,
            "zero-sized congestion control window is nonsense"
        );

        // A controller that computes its own sending rate drives the bucket directly; the
        // window- and RTT-derived refill below is used only when no rate is reported.
        if let Some(pacing_rate) = rate.pacing_rate {
            return self.delay_at_rate(pacing_rate, bytes_to_send, mtu, now);
        }

        let inputs = WindowInputs { window, mtu };
        if self.last_window_inputs != Some(inputs) {
            self.capacity = optimal_capacity(smoothed_rtt, window, mtu);

            // here we cap the number of bytes sent at once during a burst
            self.tokens = self.capacity.min(self.tokens);
            self.debt = self.capacity.min(self.debt);
            self.last_window_inputs = Some(inputs);
        }

        // we disable pacing for extremely large windows
        if window > u64::from(u32::MAX) {
            return None;
        }

        if smoothed_rtt.as_nanos() == 0 {
            return None;
        }

        // 5/4 of a window per RTT. Earned before the bucket is read, so time it sat full
        // after a burst is not credited again once the burst is sent.
        let speed = Speed {
            bytes: 5 * u128::from(window),
            nanos: 4 * smoothed_rtt.as_nanos(),
        };
        self.earn(now, speed);

        // Capped at the burst budget so that a datagram larger than the whole bucket, such as an
        // MTU probe on a slow path, still goes once the bucket is full.
        let target = Ord::min(bytes_to_send, self.capacity);

        // if we can already send a packet, there is no need for delay
        if self.debt == 0 && self.tokens >= target {
            return None;
        }

        // Wait for the shortfall only, as the rate path does.
        Some(self.release(target, speed))
    }

    /// Return how long we need to wait before sending `bytes_to_send` when the congestion
    /// controller dictates an explicit `pacing_rate` in bytes/sec.
    ///
    /// Credit accumulates in `tokens` at `pacing_rate` for the time elapsed since the last
    /// refill, bounded by a burst budget derived from that same rate. If the credit on hand
    /// is short, the returned instant is when the shortfall will have been earned.
    fn delay_at_rate(
        &mut self,
        pacing_rate: u64,
        bytes_to_send: u64,
        mtu: u16,
        now: Instant,
    ) -> Option<Instant> {
        // A rate of zero would divide by zero below.
        let rate = pacing_rate.max(1);

        let capacity = rate_capacity(rate, mtu);
        if capacity != self.capacity {
            self.capacity = capacity;
            // here we cap the number of bytes sent at once during a burst
            self.tokens = self.capacity.min(self.tokens);
            self.debt = self.capacity.min(self.debt);
        }
        // Invalidate the window path's cache: its inputs no longer describe `capacity`.
        self.last_window_inputs = None;

        let speed = Speed {
            bytes: u128::from(rate),
            nanos: 1_000_000_000,
        };
        self.earn(now, speed);

        // Capped at the burst budget so that a `bytes_to_send` exceeding the whole bucket is
        // still released eventually, rather than waiting for a level the bucket never reaches.
        let target = Ord::min(bytes_to_send, self.capacity);
        if self.debt == 0 && self.tokens >= target {
            return None;
        }

        // Wait for the shortfall only. Deriving the delay from `bytes_to_send` would re-arm
        // the same interval on every poll and never retire, stalling the connection.
        Some(self.release(target, speed))
    }
}

/// The controller output a [`Pacer`] refills at.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rate {
    /// Congestion window in bytes. Without a `pacing_rate`, the bucket refills at one window per
    /// smoothed RTT, sped up by 5/4.
    pub window: u64,
    /// Bytes per second, which takes precedence over the window when present.
    /// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-07.html#name-pacing-rate-cpacing_rate>
    pub pacing_rate: Option<u64>,
}

/// Calculates a pacer capacity for a pacing rate
///
/// Burst intervals trade distributing datagrams over time against waking the connection up more
/// often than user-space timer accuracy can service; overshooting one by more than 25% loses the
/// tokens for the extra elapsed time.
pub(crate) fn rate_capacity(pacing_rate: u64, mtu: u16) -> u64 {
    let mtu = u64::from(mtu);
    let bytes_in =
        |interval: Duration| ((pacing_rate as u128 * interval.as_nanos()) / 1_000_000_000) as u64;

    let target_capacity = bytes_in(TARGET_BURST_INTERVAL);
    // Never restrict capacity below one MTU.
    let max_capacity = Ord::max(bytes_in(MAX_BURST_INTERVAL), mtu);

    // Batch the greater of `TARGET_BURST_INTERVAL` or `MIN_BURST_SIZE` worth of traffic at a
    // time, limited to at most `MAX_BURST_INTERVAL` worth to avoid inducing excessive latency.
    Ord::min(
        max_capacity,
        target_capacity.clamp(MIN_BURST_SIZE * mtu, MAX_BURST_SIZE * mtu),
    )
}

/// Calculates a pacer capacity for a certain window and RTT, which imply a rate
fn optimal_capacity(smoothed_rtt: Duration, window: u64, mtu: u16) -> u64 {
    let rtt = smoothed_rtt.as_nanos().max(1);
    let rate = u64::try_from(window as u128 * 1_000_000_000 / rtt).unwrap_or(u64::MAX);
    rate_capacity(rate, mtu)
}

/// Period of traffic to batch together on a reasonably fast connection
const TARGET_BURST_INTERVAL: Duration = Duration::from_millis(2);

/// Maximum period of traffic to batch together on a slow connection
///
/// Takes precedence over [`MIN_BURST_SIZE`].
const MAX_BURST_INTERVAL: Duration = Duration::from_millis(10);

/// Minimum number of datagrams to batch together, so long as we won't have to wait for more than
/// [`MAX_BURST_INTERVAL`]
const MIN_BURST_SIZE: u64 = 10;

/// Creating 256 packets took 1ms in a benchmark, so larger bursts don't make sense.
const MAX_BURST_SIZE: u64 = 256;

#[cfg(test)]
mod tests {
    use super::*;

    /// 100 Mbit/s in bytes/sec, the rate used by the controller-paced tests.
    const TEST_PACING_RATE: u64 = 12_500_000;

    /// The output of a controller that does not compute a rate of its own, as Cubic.
    fn unpaced_metrics(window: u64) -> Rate {
        Rate {
            window,
            pacing_rate: None,
        }
    }

    /// The output of a delay-based controller such as BBR3, which always computes a rate.
    fn paced_metrics(window: u64, pacing_rate: u64) -> Rate {
        Rate {
            window,
            pacing_rate: Some(pacing_rate),
        }
    }

    /// Polls `pacer` repeatedly at the single instant `now`, transmitting one `mtu`-sized
    /// datagram each time it is allowed to, until it asks the caller to wait.
    ///
    /// Returns the instant the pacer wants to be polled again and the number of bytes
    /// emitted before it blocked, or `None` if it never blocked.
    fn burst_until_blocked(
        pacer: &mut Pacer,
        rtt: Duration,
        mtu: u16,
        now: Instant,
        metrics: Rate,
    ) -> Option<(Instant, u64)> {
        let mut sent = 0;
        for _ in 0..10_000 {
            match pacer.delay(rtt, u64::from(mtu), mtu, now, metrics) {
                Some(resume) => return Some((resume, sent)),
                None => {
                    pacer.on_transmit(mtu);
                    sent += u64::from(mtu);
                }
            }
        }
        None
    }

    /// Drives an always-backlogged sender through `pacer` for `duration` of simulated time the
    /// way `poll_transmit` does: send whenever the pacer allows it, otherwise jump to the instant
    /// it asked to be polled again. Each allowed send emits `batch` datagrams, including the
    /// previous packet still being built when the transport checks the next. Returns bytes sent.
    fn bytes_sent_over(
        pacer: &mut Pacer,
        rtt: Duration,
        mtu: u16,
        start: Instant,
        duration: Duration,
        metrics: Rate,
        batch: u16,
    ) -> u64 {
        /// Guards against a pacer that never advances time; above the ~170k polls a correct
        /// pacer needs for ten seconds at [`TEST_PACING_RATE`].
        const MAX_POLLS: u64 = 1_000_000;

        let deadline = start.saturating_add(duration);
        let mut at = start;
        let mut sent = 0;
        let mut polls = 0;
        while at < deadline {
            polls += 1;
            assert!(
                polls < MAX_POLLS,
                "pacer made no progress: {sent} bytes emitted without reaching the deadline"
            );
            match pacer.delay(rtt, u64::from(mtu) * u64::from(batch), mtu, at, metrics) {
                None => {
                    for _ in 0..batch {
                        pacer.on_transmit(mtu);
                        sent += u64::from(mtu);
                    }
                }
                Some(resume) => at = resume,
            }
        }
        sent
    }

    #[test]
    fn blocks_greedy_sender_at_controller_pacing_rate() {
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let window = 2_000_000;
        let now = Instant::now();
        let metrics = paced_metrics(window, TEST_PACING_RATE);
        let mut pacer = Pacer::new(rtt, window, mtu, now);

        // Honouring a finite rate is only possible by delaying, so a sender polling at a
        // single instant must eventually be told to wait.
        assert!(
            burst_until_blocked(&mut pacer, rtt, mtu, now, metrics).is_some(),
            "pacer never blocked while polled at a single instant, so the controller's \
             pacing rate is not being enforced"
        );
    }

    /// A datagram larger than the whole bucket, as an MTU probe on a slow path, goes once the
    /// bucket is full rather than waiting for a level it never reaches
    #[test]
    fn releases_a_datagram_larger_than_the_bucket() {
        let mtu = 1200;
        let rtt = Duration::from_millis(500);
        let window = 12_000;
        let start = Instant::now();
        for metrics in [unpaced_metrics(window), paced_metrics(window, 24_000)] {
            let mut pacer = Pacer::new(rtt, window, mtu, start);
            assert_eq!(pacer.capacity, u64::from(mtu));
            assert_eq!(pacer.delay(rtt, 1500, mtu, start, metrics), None);

            pacer.on_transmit(1500);
            let resume = pacer
                .delay(rtt, 1500, mtu, start, metrics)
                .expect("an empty bucket waits");
            let later = resume.saturating_add(Duration::from_millis(1));
            assert_eq!(pacer.delay(rtt, 1500, mtu, later, metrics), None);
        }
    }

    #[test]
    fn pacing_delay_unblocks_once_it_expires() {
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let window = 2_000_000;
        let now = Instant::now();
        let metrics = paced_metrics(window, TEST_PACING_RATE);
        let mut pacer = Pacer::new(rtt, window, mtu, now);

        let (resume, _) = burst_until_blocked(&mut pacer, rtt, mtu, now, metrics)
            .expect("pacer must block once the burst budget is spent");

        // `poll_transmit` re-runs when the pacing timer fires. If the pacer re-derives the
        // same delay from the new `now` it would re-arm forever and the connection stalls.
        assert_eq!(
            pacer.delay(rtt, u64::from(mtu), mtu, resume, metrics),
            None,
            "the delay the pacer asked for must be long enough to unblock the send"
        );
    }

    #[test]
    fn sub_nanosecond_shortfall_still_waits() {
        let mtu = 1500;
        let rtt = Duration::from_micros(1);
        let window = 2_000_000;
        let now = Instant::now();
        // 33 GB/s, as BBR3's Startup derives from a microsecond RTT: three bytes take under a
        // nanosecond to earn.
        let metrics = paced_metrics(window, 33_000_000_000);
        let mut pacer = Pacer::new(rtt, window, mtu, now);
        pacer.delay(rtt, u64::from(mtu), mtu, now, metrics);
        pacer.tokens = u64::from(mtu) - 3;

        let resume = pacer
            .delay(rtt, u64::from(mtu), mtu, now, metrics)
            .expect("three bytes short must wait");
        assert!(
            resume > now,
            "the pacer re-armed its timer at the current instant"
        );
        assert_eq!(pacer.delay(rtt, u64::from(mtu), mtu, resume, metrics), None);
    }

    #[test]
    fn sub_nanosecond_window_refill_still_waits() {
        let mtu = 1500;
        // A loopback RTT and the largest window that is still paced: the whole burst budget
        // refills in under a nanosecond.
        let rtt = Duration::from_micros(1);
        let window = u64::from(u32::MAX);
        let now = Instant::now();
        let metrics = unpaced_metrics(window);
        let mut pacer = Pacer::new(rtt, window, mtu, now);

        let (resume, _) = burst_until_blocked(&mut pacer, rtt, mtu, now, metrics)
            .expect("the burst budget runs out at a single instant");
        assert!(
            resume > now,
            "the pacer re-armed its timer at the current instant"
        );
        assert_eq!(pacer.delay(rtt, u64::from(mtu), mtu, resume, metrics), None);
    }

    #[test]
    fn repays_a_packet_sent_past_the_burst_budget() {
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let start = Instant::now();
        for rate in [1_250, 12_500, 62_500, 125_000] {
            let metrics = paced_metrics(1_000_000, rate);
            let mut pacer = Pacer::new(rtt, 1_000_000, mtu, start);
            assert_eq!(
                pacer.delay(rtt, 2 * u64::from(mtu), mtu, start, metrics),
                None
            );
            assert_eq!(pacer.capacity, u64::from(mtu));
            pacer.on_transmit(mtu);
            pacer.on_transmit(mtu);

            let packet_time = Duration::from_nanos((u64::from(mtu) * 1_000_000_000).div_ceil(rate));
            let resume = start.saturating_add(packet_time * 2);
            assert_eq!(
                pacer.delay(rtt, u64::from(mtu), mtu, start, metrics),
                Some(resume)
            );
            // Earning one packet repays the overdraw; the next packet still needs credit.
            assert_eq!(
                pacer.delay(
                    rtt,
                    u64::from(mtu),
                    mtu,
                    start.saturating_add(packet_time),
                    metrics
                ),
                Some(resume),
            );
            assert_eq!(pacer.delay(rtt, u64::from(mtu), mtu, resume, metrics), None);
        }
    }

    #[test]
    fn capacity_changes_bound_unpaced_debt() {
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let start = Instant::now();
        for rate in [1_250, 12_500, 62_500, 125_000] {
            for explicit_rate in [false, true] {
                let mut pacer = Pacer::new(rtt, 2_000_000, mtu, start);
                burst_until_blocked(
                    &mut pacer,
                    rtt,
                    mtu,
                    start,
                    paced_metrics(2_000_000, TEST_PACING_RATE),
                )
                .expect("the initial burst is finite");
                // Unpaced traffic can spend more than the pending datagram's credit.
                for _ in 0..10 {
                    pacer.on_transmit(mtu);
                }
                assert!(pacer.debt > u64::from(mtu));

                // The window path refills at 1.25 windows per RTT.
                let metrics = Rate {
                    window: rate / 25,
                    pacing_rate: explicit_rate.then_some(rate),
                };
                let resume = start.saturating_add(Duration::from_nanos(
                    (2 * u64::from(mtu) * 1_000_000_000).div_ceil(rate),
                ));
                assert_eq!(
                    pacer.delay(rtt, u64::from(mtu), mtu, start, metrics),
                    Some(resume)
                );
                assert_eq!(pacer.debt, u64::from(mtu));
                assert_eq!(pacer.delay(rtt, u64::from(mtu), mtu, resume, metrics), None);
            }
        }
    }

    #[test]
    fn aggregate_throughput_matches_controller_pacing_rate() {
        const SECONDS: u64 = 10;

        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let window = 2_000_000;
        let start = Instant::now();
        for rate in [
            1_250,
            12_500,
            62_500,
            125_000,
            187_500,
            249_999,
            250_000,
            TEST_PACING_RATE,
        ] {
            for batch in [1, 2] {
                let metrics = paced_metrics(window, rate);
                let mut pacer = Pacer::new(rtt, window, mtu, start);
                let sent = bytes_sent_over(
                    &mut pacer,
                    rtt,
                    mtu,
                    start,
                    Duration::from_secs(SECONDS),
                    metrics,
                    batch,
                );

                let expected = rate * SECONDS;
                // Initial credit and the final batch account for the only allowed overshoot.
                let slack = rate_capacity(rate, mtu) + u64::from(batch) * u64::from(mtu);
                assert!(
                    sent <= expected + slack,
                    "rate {rate}, batch {batch}: emitted {sent} bytes, allowed {expected} + {slack}"
                );
                assert!(
                    sent + slack >= expected,
                    "rate {rate}, batch {batch}: emitted {sent} bytes, expected {expected}"
                );
            }
        }
    }

    /// Asking again before the named release, with the same inputs and nothing sent, names the
    /// same release, and the release lets the send go. A transport's timer armed for it stays put
    /// however often the connection is polled meanwhile.
    #[test]
    fn asking_again_keeps_the_release() {
        use rand::{RngExt, SeedableRng};

        let mut rng = rand_pcg::Pcg32::seed_from_u64(7);
        let start = Instant::now();
        for _ in 0..2_000 {
            let mtu = 1200;
            let rtt = Duration::from_nanos(rng.random_range(1_000..200_000_000));
            let window = rng.random_range(u64::from(mtu)..50_000_000);
            let rate = match rng.random_bool(0.5) {
                true => paced_metrics(window, rng.random_range(1..10_000_000_000)),
                false => unpaced_metrics(window),
            };
            let bytes = rng.random_range(1..=4 * u64::from(mtu));
            let mut pacer = Pacer::new(rtt, window, mtu, start);
            let mut now = start;
            let mut release = None;
            for _ in 0..rng.random_range(1..50) {
                now = now.saturating_add(Duration::from_nanos(rng.random_range(0..100_000)));
                match pacer.delay(rtt, bytes, mtu, now, rate) {
                    None => pacer.on_transmit(mtu),
                    Some(at) => {
                        release = Some(at);
                        break;
                    }
                }
            }
            let Some(release) = release else { continue };

            let mut asked = now;
            for _ in 0..rng.random_range(1..5) {
                let wait = release.duration_since(asked).as_nanos() as u64;
                asked = asked.saturating_add(Duration::from_nanos(rng.random_range(0..wait)));
                assert_eq!(
                    pacer.delay(rtt, bytes, mtu, asked, rate),
                    Some(release),
                    "{rate:?} {rtt:?}: asking at {asked:?} moved the release"
                );
            }
            assert_eq!(pacer.delay(rtt, bytes, mtu, release, rate), None);
        }
    }

    /// A rate change mid-refill keeps what the old rate earned, and the release it names
    /// is when the new rate earns the rest
    #[test]
    fn rate_change_mid_refill() {
        let mtu = 1200;
        let rtt = Duration::from_millis(50);
        let window = 2_000_000;
        let start = Instant::now();
        let mut pacer = Pacer::new(rtt, window, mtu, start);
        // Both rates leave a one-datagram bucket, so a capacity change caps nothing.
        let slow = paced_metrics(window, 60_000);
        let fast = paced_metrics(window, 120_000);
        assert_eq!(pacer.delay(rtt, u64::from(mtu), mtu, start, slow), None);
        assert_eq!(pacer.capacity, u64::from(mtu));
        pacer.on_transmit(mtu);

        // Half the datagram at 60 kB/s takes 10 ms; the other half at 120 kB/s another 5 ms.
        let half = start.saturating_add(Duration::from_millis(10));
        assert_eq!(
            pacer.delay(rtt, u64::from(mtu), mtu, half, slow),
            Some(start.saturating_add(Duration::from_millis(20)))
        );
        let release = half.saturating_add(Duration::from_millis(5));
        assert_eq!(
            pacer.delay(rtt, u64::from(mtu), mtu, half, fast),
            Some(release)
        );
        assert_eq!(
            pacer.delay(
                rtt,
                u64::from(mtu),
                mtu,
                half.saturating_add(Duration::from_millis(2)),
                fast
            ),
            Some(release)
        );
        assert_eq!(pacer.delay(rtt, u64::from(mtu), mtu, release, fast), None);
    }

    /// A sender polled far more often than it earns a byte, as a busy connection's driver is,
    /// still sends at the controller's rate: each refill carries the fraction of a byte it
    /// did not credit.
    #[test]
    fn frequent_polls_keep_the_rate() {
        let mtu = 1200;
        let rtt = Duration::from_millis(50);
        let window = 2_000_000;
        // 64 kB/s: a byte every 15.6 µs, polled every 10 µs.
        let rate = 64_000;
        let metrics = paced_metrics(window, rate);
        let start = Instant::now();
        let mut pacer = Pacer::new(rtt, window, mtu, start);
        let mut sent = 0;
        let mut now = start;
        let end = start.saturating_add(Duration::from_secs(10));
        while now < end {
            if pacer
                .delay(rtt, u64::from(mtu), mtu, now, metrics)
                .is_none()
            {
                pacer.on_transmit(mtu);
                sent += u64::from(mtu);
            }
            now = now.saturating_add(Duration::from_micros(10));
        }
        let expected = rate * 10;
        let slack = rate_capacity(rate, mtu) + u64::from(mtu);
        assert!(
            sent + slack >= expected,
            "sent {sent} bytes, expected {expected}"
        );
    }

    #[test]
    fn does_not_panic_on_bad_instant() {
        let old_instant = Instant::now();
        let new_instant = old_instant.saturating_add(Duration::from_micros(15));
        let rtt = Duration::from_micros(400);

        assert!(
            Pacer::new(rtt, 30000, 1500, new_instant)
                .delay(
                    Duration::from_micros(0),
                    0,
                    1500,
                    old_instant,
                    unpaced_metrics(1),
                )
                .is_none()
        );
        assert!(
            Pacer::new(rtt, 30000, 1500, new_instant)
                .delay(
                    Duration::from_micros(0),
                    1600,
                    1500,
                    old_instant,
                    unpaced_metrics(1),
                )
                .is_none()
        );
        assert!(
            Pacer::new(rtt, 30000, 1500, new_instant)
                .delay(
                    Duration::from_micros(0),
                    1500,
                    1500,
                    old_instant,
                    unpaced_metrics(3000),
                )
                .is_none()
        );
    }

    #[test]
    fn derives_initial_capacity() {
        let window = 2_000_000;
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let now = Instant::now();

        let pacer = Pacer::new(rtt, window, mtu, now);
        assert_eq!(
            pacer.capacity,
            (window as u128 * TARGET_BURST_INTERVAL.as_nanos() / rtt.as_nanos()) as u64
        );
        assert_eq!(pacer.tokens, pacer.capacity);

        let pacer = Pacer::new(Duration::from_millis(0), window, mtu, now);
        assert_eq!(pacer.capacity, MAX_BURST_SIZE * mtu as u64);
        assert_eq!(pacer.tokens, pacer.capacity);

        let pacer = Pacer::new(rtt, 1, mtu, now);
        assert_eq!(pacer.capacity, mtu as u64);
        assert_eq!(pacer.tokens, pacer.capacity);
    }

    #[test]
    fn adjusts_capacity() {
        let window = 2_000_000;
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let now = Instant::now();

        let mut pacer = Pacer::new(rtt, window, mtu, now);
        assert_eq!(
            pacer.capacity,
            (window as u128 * TARGET_BURST_INTERVAL.as_nanos() / rtt.as_nanos()) as u64
        );
        assert_eq!(pacer.tokens, pacer.capacity);
        let initial_tokens = pacer.tokens;

        pacer.delay(rtt, mtu as u64, mtu, now, unpaced_metrics(window * 2));
        assert_eq!(
            pacer.capacity,
            (2 * window as u128 * TARGET_BURST_INTERVAL.as_nanos() / rtt.as_nanos()) as u64
        );
        assert_eq!(pacer.tokens, initial_tokens);

        pacer.delay(rtt, mtu as u64, mtu, now, unpaced_metrics(window / 2));
        assert_eq!(
            pacer.capacity,
            (window as u128 / 2 * TARGET_BURST_INTERVAL.as_nanos() / rtt.as_nanos()) as u64
        );
        assert_eq!(pacer.tokens, initial_tokens / 2);

        pacer.delay(rtt, mtu as u64, mtu * 2, now, unpaced_metrics(window));
        assert_eq!(
            pacer.capacity,
            (window as u128 * TARGET_BURST_INTERVAL.as_nanos() / rtt.as_nanos()) as u64
        );

        pacer.delay(rtt, mtu as u64, 20_000, now, unpaced_metrics(window));
        assert_eq!(pacer.capacity, 20_000_u64 * MIN_BURST_SIZE);
    }

    #[test]
    fn computes_pause_correctly() {
        let window = 2_000_000u64;
        let mtu = 1000;
        let rtt = Duration::from_millis(50);
        let old_instant = Instant::now();

        let mut pacer = Pacer::new(rtt, window, mtu, old_instant);
        let packet_capacity = pacer.capacity / mtu as u64;

        for _ in 0..packet_capacity {
            assert_eq!(
                pacer.delay(rtt, mtu as u64, mtu, old_instant, unpaced_metrics(window)),
                None,
                "When capacity is available packets should be sent immediately"
            );

            pacer.on_transmit(mtu);
        }

        // The bucket refills the whole budget in this long, at 5/4 of a window per RTT
        let pace_duration = Duration::from_nanos((TARGET_BURST_INTERVAL.as_nanos() * 4 / 5) as u64);

        // The send waits for its own datagram's credit, not for the whole budget
        assert_eq!(
            pacer.delay(rtt, mtu as u64, mtu, old_instant, unpaced_metrics(window)),
            Some(old_instant.saturating_add(pace_duration / packet_capacity as u32)),
        );
        // Refill half of the tokens
        assert_eq!(
            pacer.delay(
                rtt,
                mtu as u64,
                mtu,
                old_instant.saturating_add(pace_duration / 2),
                unpaced_metrics(window),
            ),
            None
        );
        assert_eq!(pacer.tokens, pacer.capacity / 2);

        for _ in 0..packet_capacity / 2 {
            assert_eq!(
                pacer.delay(rtt, mtu as u64, mtu, old_instant, unpaced_metrics(window)),
                None,
                "When capacity is available packets should be sent immediately"
            );

            pacer.on_transmit(mtu);
        }

        // Refill all capacity by waiting more than the expected duration
        assert_eq!(
            pacer.delay(
                rtt,
                mtu as u64,
                mtu,
                old_instant.saturating_add(pace_duration * 3 / 2),
                unpaced_metrics(window),
            ),
            None
        );
        assert_eq!(pacer.tokens, pacer.capacity);
    }

    #[test]
    fn derives_burst_budget_from_controller_pacing_rate() {
        let window = 2_000_000;
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let now = Instant::now();
        // A window twice the one the pacer was built with must not disturb a budget the
        // controller's rate determines.
        let metrics = paced_metrics(window * 2, TEST_PACING_RATE);
        let mut pacer = Pacer::new(rtt, window, mtu, now);

        pacer.delay(rtt, u64::from(mtu), mtu, now, metrics);

        assert_eq!(pacer.capacity, rate_capacity(TEST_PACING_RATE, mtu));
        // 2ms of traffic at 100 Mbit/s, i.e. `TARGET_BURST_INTERVAL` worth.
        assert_eq!(pacer.capacity, 25_000);
    }

    #[test]
    fn pacing_delay_covers_exactly_the_token_shortfall() {
        // 200 MB/s in bytes/s
        const RATE: u64 = 200_000_000;

        let window = 2_000_000;
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let now = Instant::now();
        let metrics = paced_metrics(window, RATE);
        let mut pacer = Pacer::new(rtt, window, mtu, now);

        let (resume, _) = burst_until_blocked(&mut pacer, rtt, mtu, now, metrics)
            .expect("pacer must block once the burst budget is spent");

        // The wait pays for the credit still missing, not for the whole datagram: charging
        // for bytes already covered by tokens on hand would pace below `pacing_rate`.
        let deficit = u64::from(mtu) - pacer.tokens;
        assert_eq!(
            resume - now,
            Duration::from_secs_f64(deficit as f64 / RATE as f64)
        );
    }

    #[test]
    fn burst_is_bounded_by_the_target_interval() {
        let window = 2_000_000;
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let now = Instant::now();
        let metrics = paced_metrics(window, TEST_PACING_RATE);
        let mut pacer = Pacer::new(rtt, window, mtu, now);

        let (_, burst) = burst_until_blocked(&mut pacer, rtt, mtu, now, metrics)
            .expect("pacer must block once the burst budget is spent");

        // Bursting more than `TARGET_BURST_INTERVAL` worth of traffic is what fills bottleneck
        // queues; falling far short of it wakes the connection up more often than the timer can
        // service. One datagram of slack either way is inherent in releasing whole datagrams.
        let budget = rate_capacity(TEST_PACING_RATE, mtu);
        assert!(
            burst <= budget + u64::from(mtu),
            "burst of {burst} bytes overshoots the {budget} byte budget by over one datagram"
        );
        assert!(
            burst + u64::from(mtu) >= budget,
            "burst of {burst} bytes undershoots the {budget} byte budget by over one datagram"
        );
    }

    #[test]
    fn shrinks_burst_budget_when_pacing_rate_drops() {
        let window = 2_000_000;
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let now = Instant::now();
        let fast = paced_metrics(window, TEST_PACING_RATE);
        let slow = paced_metrics(window, TEST_PACING_RATE / 10);
        let mut pacer = Pacer::new(rtt, window, mtu, now);

        // Earn credit at the high rate, as during a ProbeBW_UP phase...
        assert_eq!(pacer.delay(rtt, u64::from(mtu), mtu, now, fast), None);
        assert_eq!(pacer.capacity, rate_capacity(TEST_PACING_RATE, mtu));

        // ...then a gain change lowers it. Credit earned at the old rate must not survive as a
        // burst the new rate cannot pay for.
        pacer.delay(rtt, u64::from(mtu), mtu, now, slow);

        let budget = rate_capacity(TEST_PACING_RATE / 10, mtu);
        assert_eq!(pacer.capacity, budget);
        assert!(
            pacer.tokens <= budget,
            "{} tokens outlive the {budget} byte budget of the lowered rate",
            pacer.tokens
        );
    }

    #[test]
    fn rate_path_does_not_leave_stale_window_capacity() {
        let window = 2_000_000;
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let now = Instant::now();
        let mut pacer = Pacer::new(rtt, window, mtu, now);

        // A controller free to report a rate on some calls and not on others is within what
        // `Rate` allows. The rate path leaves its own budget behind...
        pacer.delay(
            rtt,
            u64::from(mtu),
            mtu,
            now,
            paced_metrics(window, TEST_PACING_RATE),
        );
        assert_eq!(pacer.capacity, rate_capacity(TEST_PACING_RATE, mtu));

        // ...so the window path must not mistake it for a budget of its own, even though
        // neither the window nor the MTU it keys on has changed.
        pacer.delay(rtt, u64::from(mtu), mtu, now, unpaced_metrics(window));

        assert_eq!(
            pacer.capacity,
            optimal_capacity(rtt, window, mtu),
            "the window path kept a burst budget the rate path derived"
        );
    }
}

#[cfg(kani)]
mod proofs;
