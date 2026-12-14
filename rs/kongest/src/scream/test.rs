use std::collections::VecDeque;

use super::*;
use crate::{Acked, Lost, StampSent};

const MTU: u16 = 1200;
const PROPAGATION: Duration = Duration::from_millis(20);
const TICK: Duration = Duration::from_millis(1);

fn scream(now: Instant, config: Config) -> Scream {
    Scream::new(
        Arc::new(config),
        Init {
            now,
            mtu: MTU,
            rtt: Duration::from_millis(333),
            seed: 0,
        },
    )
}

/// A packet on its way
struct Flight {
    sent: Instant,
    /// When it reaches the peer
    arrival: Instant,
    /// When its ACK reaches the sender
    acked: Instant,
}

/// A sender driving a [`Scream`] up through a FIFO bottleneck, with an ACK for every packet
/// coming straight back, on a mocked clock
struct Path {
    scream: Scream,
    now: Instant,
    /// The bottleneck's rate in bytes per second
    rate: f64,
    /// When the bottleneck finishes serving what it holds
    busy_until: Instant,
    /// The peer's clock basis, which its receive times count from
    basis: Instant,
    /// How much faster the peer's clock runs, in parts per million
    drift_ppm: f64,
    /// The media's rate in bytes per second, or `None` for an encoder that follows the
    /// controller's estimate
    media: Option<f64>,
    /// Media bytes written and not yet sent
    backlog: f64,
    flights: VecDeque<Flight>,
    in_flight: u64,
    srtt: Option<Duration>,
    /// Each packet's queueing delay at the bottleneck
    queue: Vec<Duration>,
    delivered: u64,
}

impl Path {
    fn new(rate: f64, media: Option<f64>, config: Config) -> Self {
        let now = Instant::now();
        Self {
            scream: scream(now, config),
            now,
            rate,
            busy_until: now,
            basis: now.saturating_sub(Duration::from_secs(1)),
            drift_ppm: 0.0,
            media,
            backlog: 0.0,
            flights: VecDeque::new(),
            in_flight: 0,
            srtt: None,
            queue: Vec::new(),
            delivered: 0,
        }
    }

    /// Runs for `duration`, returning the bytes delivered and each packet's queueing delay
    fn run(&mut self, duration: Duration) -> (u64, Vec<Duration>) {
        let (delivered, queued) = (self.delivered, self.queue.len());
        let end = self.now.saturating_add(duration);
        while self.now < end {
            self.now = self.now.saturating_add(TICK);
            self.deliver();
            self.send();
        }
        (self.delivered - delivered, self.queue[queued..].to_vec())
    }

    fn send(&mut self) {
        let media = self.media.unwrap_or(self.scream.target_rate);
        self.backlog += media * TICK.as_secs_f64();
        let bytes = u64::from(MTU);
        while self.backlog >= bytes as f64
            && self.in_flight + bytes <= self.scream.window()
            && self.scream.pace(self.now, bytes).is_none()
        {
            self.backlog -= bytes as f64;
            self.in_flight += bytes;
            self.scream.stamp_sent(Sent {
                now: self.now,
                bytes: MTU,
                in_flight: self.in_flight,
            });
            let start = Ord::max(self.busy_until, self.now);
            self.queue.push(start - self.now);
            self.busy_until =
                start.saturating_add(Duration::from_secs_f64(bytes as f64 / self.rate));
            let arrival = self.busy_until.saturating_add(PROPAGATION);
            self.flights.push_back(Flight {
                sent: self.now,
                arrival,
                acked: arrival.saturating_add(PROPAGATION),
            });
        }
    }

    fn deliver(&mut self) {
        let mut acked = Vec::new();
        while self.flights.front().is_some_and(|f| f.acked <= self.now) {
            let flight = self.flights.pop_front().unwrap();
            let elapsed = flight.arrival - self.basis;
            acked.push(Acked {
                sent: flight.sent,
                bytes: MTU,
                packet: Packet::default(),
                received: Some(elapsed.mul_f64(1.0 + self.drift_ppm / 1e6)),
            });
            let rtt = self.now - flight.sent;
            self.srtt = Some(self.srtt.map_or(rtt, |srtt| (srtt * 7 + rtt) / 8));
        }
        if acked.is_empty() {
            return;
        }
        let bytes = acked.len() as u64 * u64::from(MTU);
        self.in_flight -= bytes;
        self.delivered += bytes;
        self.scream.on_ack(
            Ack {
                now: self.now,
                packets: &acked,
                in_flight: self.in_flight,
                app_limited: false,
                rtt: self.srtt.unwrap(),
            },
            &mut Delivery::default(),
        );
    }
}

fn percentile(delays: &mut [Duration], p: f64) -> Duration {
    delays.sort();
    delays[((delays.len() as f64 * p) as usize).min(delays.len() - 1)]
}

/// Media that follows the estimate fills a 2 Mbit/s path while its queue stays under the target
#[test]
fn fills_the_path_with_little_queue() {
    let mut path = Path::new(250_000.0, None, Config::default());
    path.run(Duration::from_secs(10));
    let (delivered, mut queue) = path.run(Duration::from_secs(10));
    let throughput = delivered as f64 / 10.0;
    let p95 = percentile(&mut queue, 0.95);
    assert!(
        throughput > 250_000.0 * 0.8,
        "carried {throughput:.0} B/s of 250000"
    );
    assert!(p95 < Duration::from_millis(60), "queue p95 {p95:?}");
}

/// When the path halves, the target rate follows within a second and the queue settles back
/// under the target
#[test]
fn follows_a_capacity_drop() {
    let mut path = Path::new(250_000.0, None, Config::default());
    path.run(Duration::from_secs(10));
    path.rate = 125_000.0;
    let mut fell = None;
    for ms in 1..=5_000 {
        path.run(TICK);
        if fell.is_none() && path.scream.target_rate() < 125_000 {
            fell = Some(ms);
        }
    }
    let fell = fell.expect("the target rate never fell to the path's");
    assert!(
        fell < 1_000,
        "the target rate fell to the path's after {fell}ms"
    );
    let (_, mut queue) = path.run(Duration::from_secs(5));
    let p95 = percentile(&mut queue, 0.95);
    assert!(
        p95 < Duration::from_millis(60),
        "queue p95 {p95:?} after the drop"
    );
}

/// The peer's clock basis is unknown and cancels out: any basis gives the same run
#[test]
fn ignores_the_peer_basis() {
    let mut windows = Vec::new();
    for basis in [Duration::ZERO, Duration::from_secs(3600)] {
        let mut path = Path::new(250_000.0, None, Config::default());
        path.basis = path.now.saturating_sub(basis);
        path.run(Duration::from_secs(10));
        windows.push(path.scream.window());
    }
    assert_eq!(windows[0], windows[1]);
}

/// A peer clock running 100ppm fast reads as a queue growing 0.1ms a second, which the base
/// delay's bounded history keeps from building into a backoff
#[test]
fn tolerates_clock_drift() {
    let mut path = Path::new(1_000_000.0, Some(125_000.0), Config::default());
    path.drift_ppm = 100.0;
    path.run(Duration::from_secs(10));
    let reacted = path.scream.last_reaction;
    for _ in 0..300 {
        path.run(Duration::from_secs(1));
        assert!(
            path.scream.qdelay < Duration::from_millis(15),
            "queue delay {:?} on an empty queue",
            path.scream.qdelay
        );
    }
    assert_eq!(
        path.scream.last_reaction, reacted,
        "backed off an empty queue"
    );
}

/// An application-limited sender's window stops growing once it covers what it sends, short
/// of the path, and it may probe while no queue builds
#[test]
fn app_limited_window_tracks_the_media() {
    let mut path = Path::new(1_000_000.0, Some(100_000.0), Config::default());
    path.run(Duration::from_secs(10));
    let window = path.scream.ref_wnd;
    path.run(Duration::from_secs(10));
    let scream = &path.scream;
    assert_eq!(
        scream.ref_wnd, window,
        "the window grew past what the media needs"
    );
    let estimate = scream.metrics().bandwidth_estimate.unwrap();
    assert!(
        (100_000..500_000).contains(&estimate),
        "estimate {estimate} for 100000 B/s of media on a 1000000 B/s path"
    );
    assert!(
        scream.metrics().probe_inflight.is_some(),
        "not probing an idle path"
    );
}

/// A quiet spell ages the base delay out as the time passing would have, so a minimum from
/// before it does not outlive the history; the minimum of windows still inside it holds
#[test]
fn base_delay_ages_across_a_quiet_spell() {
    let now = Instant::now();
    let mut base = BaseDelay::new(now);
    base.update(now, 1_000);
    base.update(now.saturating_add(BASE_INTERVAL * 3), 5_000);
    assert_eq!(base.get(), 1_000, "a minimum inside the history expired");
    base.update(
        now.saturating_add(BASE_INTERVAL * 3)
            .saturating_add(Duration::from_secs(600)),
        9_000,
    );
    assert_eq!(
        base.get(),
        9_000,
        "a minimum from before the quiet spell outlived it"
    );
}

/// Probing stops once a queue builds, and the controller backs off
#[test]
fn stops_probing_on_a_queue() {
    let mut path = Path::new(250_000.0, None, Config::default());
    path.run(Duration::from_secs(10));
    path.rate = 62_500.0;
    path.run(Duration::from_millis(500));
    assert!(path.scream.metrics().probe_inflight.is_none());
    let reacted = path.scream.last_reaction.expect("never backed off");
    assert!(path.now - reacted < Duration::from_millis(500));
}

fn lose(scream: &mut Scream, now: Instant, sent: Instant) {
    let packets = [Lost {
        sent,
        bytes: MTU,
        packet: Packet::default(),
    }];
    scream.on_loss(
        Loss {
            now,
            packets: &packets,
            in_flight: 0,
            persistent: false,
        },
        &Delivery::default(),
    );
}

/// Loss backs off once, and a loss of a packet sent before that reaction does not again
#[test]
fn loss_backs_off_once() {
    let ms = |ms| Duration::from_millis(ms);
    let now = Instant::now();
    let mut scream = scream(now, Config::default());
    scream.ref_wnd = 100_000.0;
    lose(
        &mut scream,
        now.saturating_add(ms(50)),
        now.saturating_add(ms(1)),
    );
    assert_eq!(scream.ref_wnd, 100_000.0 * BETA_LOSS);

    lose(
        &mut scream,
        now.saturating_add(ms(200)),
        now.saturating_add(ms(40)),
    );
    assert_eq!(
        scream.ref_wnd,
        100_000.0 * BETA_LOSS,
        "reacted to a loss it answered"
    );

    lose(
        &mut scream,
        now.saturating_add(ms(300)),
        now.saturating_add(ms(100)),
    );
    assert_eq!(scream.ref_wnd, 70_000.0);
    scream.update(now.saturating_add(ms(383)));
    assert_eq!(scream.ref_wnd, 100_000.0 * BETA_LOSS * BETA_LOSS);
}

/// A small delay backoff holds the increase that follows near its new inflection, even when
/// the window had grown far past the old one
#[test]
fn backoff_holds_growth_at_the_new_inflection() {
    let now = Instant::now();
    let mut scream = scream(now, Config::default());
    scream.ref_wnd = 100_000.0;
    scream.ref_wnd_i = 50_000.0;
    scream.max_bytes_in_flight = 100_000;
    scream.bytes_newly_acked = 100_000;
    // Just past half the target: alpha 0.1
    scream.qdelay_avg = Duration::from_millis(33);
    scream.update(now.saturating_add(Duration::from_millis(50)));

    // One full reaction per RTT
    let reduced = 100_000.0 * (1.0 - 0.1 / 2.0);
    assert!((scream.ref_wnd_i - 100_000.0).abs() < 1e-6);
    // 100 kB acked is about one MSS, scaled by scl at its floor; the
    // multiplicative part is zero right after congestion
    let expected = reduced + 100_000.0 * f64::from(MTU) / reduced * 0.2;
    assert!(
        (scream.ref_wnd - expected).abs() < 1e-3,
        "ref_wnd {} != {expected}",
        scream.ref_wnd
    );
}

#[test]
fn draining_queue_skips_backoff_until_delay_levels_out() {
    let now = Instant::now();
    let mut cc = scream(now, Config::default());
    cc.ref_wnd = 100_000.0;
    cc.qdelay_avg = Duration::from_millis(60);
    cc.update(now.saturating_add(cc.srtt));
    cc.qdelay_avg = Duration::from_millis(45);
    cc.update(now.saturating_add(cc.srtt * 2));
    assert_eq!(cc.ref_wnd, 50_000.0);
    cc.update(now.saturating_add(cc.srtt * 3));
    assert_eq!(cc.ref_wnd, 37_500.0);
}

#[test]
fn inflection_survives_small_recoveries_until_hold_expires() {
    let now = Instant::now();
    let mut cc = scream(now, Config::default());
    cc.ref_wnd = 100_000.0;
    cc.max_bytes_in_flight = 100_000;
    cc.bytes_newly_acked = 100_000;
    cc.qdelay_avg = Duration::from_millis(60);
    cc.update(now.saturating_add(cc.srtt));
    assert!(cc.ref_wnd > 50_000.0 && cc.ref_wnd < 52_500.0);
    cc.update(now.saturating_add(cc.srtt * 51));
    assert_eq!(cc.ref_wnd_i, 100_000.0);
    let before = cc.ref_wnd;
    cc.update(now.saturating_add(cc.srtt * 52));
    assert_eq!(cc.ref_wnd_i, before);
}

#[test]
fn jitter_filter_waits_for_congestion_then_restricts_growth() {
    let now = Instant::now();
    let mut config = Config::default();
    config.reduce_jitter(true);
    let mut cc = scream(now, config);
    cc.ref_wnd = 100_010.0;
    cc.qdelay = Duration::from_millis(40);
    cc.update_qdelay_avg(now.saturating_add(VIRTUAL_RTT));
    assert_eq!(cc.window(), 300_030);
    lose(&mut cc, now.saturating_add(VIRTUAL_RTT), now);
    cc.update_qdelay_avg(now.saturating_add(VIRTUAL_RTT * 2));
    // A saturated 1 ms difference adds 0.02, reducing headroom from 3 to 2.97.
    assert_eq!(cc.window(), 207_920);
    cc.max_bytes_in_flight = 100_000;
    cc.bytes_newly_acked = 70_007;
    cc.increase(now.saturating_add(VIRTUAL_RTT));
    assert!((cc.ref_wnd - (70_007.0 + 1200.0 / 1.06)).abs() < 1e-6);
}
