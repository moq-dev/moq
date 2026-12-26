use super::*;

use crate::gcc::api::transport::SentPacket;
use LossBasedState::*;

/// The span of one observation
const STEP: TimeDelta = TimeDelta::from_millis(250);
const PACKET: i64 = 15_000;

const fn kbps(kbps: i64) -> DataRate {
    DataRate::from_kilobits_per_sec(kbps)
}

/// The estimate follows its last two observations, so a scenario stays short.
fn short() -> LossBasedBweV2Config {
    LossBasedBweV2Config {
        min_num_observations: 1,
        observation_window_size: 2,
        ..Default::default()
    }
}

/// `count` packets of `PACKET` bytes sent over `span` from `at`, the last `lost` of them lost
fn feedback(at: Timestamp, span: TimeDelta, count: usize, lost: usize) -> Vec<PacketResult> {
    (0..count)
        .map(|i| {
            let send_time = at + span * i as i64 / (count as i64 - 1);
            PacketResult {
                sent_packet: SentPacket {
                    send_time,
                    size: DataSize::from_bytes(PACKET),
                    ..Default::default()
                },
                receive_time: match i < count - lost {
                    true => send_time + STEP,
                    false => Timestamp::plus_infinity(),
                },
                ambiguous_receive_time: false,
            }
        })
        .collect()
}

/// An estimator fed one observation after another
struct Flow {
    bwe: LossBasedBweV2,
    /// The delay-based estimate that comes with each observation
    delay: DataRate,
    in_alr: bool,
    now: Timestamp,
}

impl Flow {
    /// An estimator that has seen nothing, whose first observation comes with `delay`
    fn unfed(config: LossBasedBweV2Config, delay: DataRate) -> Self {
        Self {
            bwe: LossBasedBweV2::new(config),
            delay,
            in_alr: false,
            now: Timestamp::zero(),
        }
    }

    /// An estimator that lossless feedback started at `start`, which the delay-based estimate
    /// then leaves unbounded
    fn new(config: LossBasedBweV2Config, start: DataRate) -> Self {
        let mut flow = Self::unfed(config, start);
        flow.feed(2, 0);
        assert_eq!(flow.bwe.get_loss_based_result().bandwidth_estimate, start);
        flow.delay = DataRate::plus_infinity();
        flow
    }

    fn update(&mut self, packets: &[PacketResult]) -> (DataRate, LossBasedState) {
        self.bwe
            .update_bandwidth_estimate(packets, self.delay, self.in_alr);
        let result = self.bwe.get_loss_based_result();
        (result.bandwidth_estimate, result.state)
    }

    /// Feeds one observation of `count` packets, `lost` of them lost.
    fn feed(&mut self, count: usize, lost: usize) -> (DataRate, LossBasedState) {
        let packets = feedback(self.now, STEP, count, lost);
        self.now += STEP;
        self.update(&packets)
    }

    /// Feeds lossless observations until the state is `state`, returning the estimate.
    fn recover(&mut self, state: LossBasedState) -> DataRate {
        for _ in 0..100 {
            let (estimate, now) = self.feed(2, 0);
            if now == state {
                return estimate;
            }
        }
        panic!("never reached {state:?}");
    }
}

/// An estimator disabled by its settings, or by invalid ones, passes the delay-based estimate on.
#[test]
fn an_unusable_config_disables_the_estimator() {
    assert!(LossBasedBweV2::new(short()).is_enabled());
    for (case, config) in [
        (
            "disabled",
            LossBasedBweV2Config {
                enabled: false,
                ..short()
            },
        ),
        (
            "no rampup",
            LossBasedBweV2Config {
                bw_rampup_upper_bound_factor: 0.0,
                ..short()
            },
        ),
        (
            "negative candidate",
            LossBasedBweV2Config {
                candidate_factors: vec![-1.3, 1.1],
                ..short()
            },
        ),
        (
            "zero candidate",
            LossBasedBweV2Config {
                candidate_factors: vec![0.0, 1.1],
                ..short()
            },
        ),
        (
            "no candidates",
            LossBasedBweV2Config {
                candidate_factors: vec![1.0],
                acked_rate_candidate: false,
                delay_based_candidate: false,
                ..short()
            },
        ),
    ] {
        let mut flow = Flow::new(config, kbps(100));
        assert!(!flow.bwe.is_enabled(), "{case}");
        flow.delay = kbps(200);
        assert_eq!(flow.feed(2, 2), (kbps(200), DelayBasedEstimate), "{case}");
        assert!(!flow.bwe.is_ready(), "{case}");
    }
}

/// An estimate needs a finite delay-based one to start from, and enough observations, each long
/// enough. Until then the delay-based estimate stands.
#[test]
fn an_estimate_waits_for_enough_feedback() {
    let unbounded = DataRate::plus_infinity();
    let mut flow = Flow::unfed(short(), unbounded);
    assert_eq!(flow.feed(2, 1), (unbounded, DelayBasedEstimate));
    assert!(!flow.bwe.is_ready(), "nothing to start from");

    let mut flow = Flow::unfed(short(), kbps(600));
    assert_eq!(flow.update(&[]), (kbps(600), DelayBasedEstimate));
    let brief = feedback(flow.now, STEP / 2, 2, 2);
    assert_eq!(flow.update(&brief), (kbps(600), DelayBasedEstimate));
    assert!(!flow.bwe.ready_to_use_in_start_phase());
    let (estimate, state) = flow.feed(2, 2);
    assert!(estimate < kbps(600) && state == Decreasing, "{estimate:?}");
    assert!(flow.bwe.ready_to_use_in_start_phase());

    let mut flow = Flow::unfed(Default::default(), kbps(600));
    for ready in [false, false, true] {
        let (estimate, _) = flow.feed(2, 2);
        assert_eq!(flow.bwe.is_ready(), ready);
        assert_eq!(estimate < kbps(600), ready, "{estimate:?}");
    }
}

/// Feedback repeated, or too brief to observe, changes nothing.
#[test]
fn repeated_feedback_changes_nothing() {
    let mut flow = Flow::new(short(), kbps(600));
    let packets = feedback(flow.now, STEP, 2, 1);
    let before = flow.update(&packets);
    assert_eq!(before.1, Decreasing);
    flow.bwe.set_acknowledged_bitrate(kbps(900));
    assert_eq!(flow.update(&packets), before);
    let brief = feedback(flow.now + STEP, STEP - TimeDelta::from_millis(1), 2, 0);
    assert_eq!(flow.update(&brief), before);
}

/// Without loss, the estimate is the delay-based one, up to the maximum.
#[test]
fn a_clean_network_follows_the_delay_based_estimate() {
    let mut flow = Flow::new(short(), kbps(600));
    for (delay, expected) in [(5000, 5000), (500, 500), (510, 510), (2000, 2000)] {
        flow.delay = kbps(delay);
        assert_eq!(flow.feed(2, 0), (kbps(expected), DelayBasedEstimate));
    }

    flow.bwe.set_min_max_bitrate(kbps(10), kbps(1000));
    assert_eq!(flow.feed(2, 0), (kbps(1000), DelayBasedEstimate));
    let (estimate, state) = flow.feed(2, 1);
    assert!(estimate < kbps(1000) && state == Decreasing);
    assert_eq!(flow.recover(DelayBasedEstimate), kbps(1000));

    // A tie between candidates goes to the higher
    let mut flow = Flow::new(short(), kbps(1000));
    flow.delay = kbps(1021);
    assert_eq!(flow.feed(2, 0), (kbps(1021), DelayBasedEstimate));
}

/// Loss cuts the estimate to a cap that shrinks as the loss grows, but not below what the peer
/// acknowledges.
#[test]
fn loss_caps_the_estimate() {
    // The cap is 100 kbit/s over the loss rate past 5%
    for (case, lost, acked, expected) in [
        ("all", 10, None, 105),
        ("half", 5, None, 222),
        ("a fifth", 2, None, 667),
        ("all, acknowledged", 10, Some(500), 500),
        ("half, acknowledged", 5, Some(100), 222),
    ] {
        let mut flow = Flow::unfed(
            LossBasedBweV2Config {
                candidate_factors: vec![1.0],
                acked_rate_candidate: false,
                ..short()
            },
            kbps(1000),
        );
        if let Some(acked) = acked {
            flow.bwe.set_acknowledged_bitrate(kbps(acked));
        }
        let (estimate, state) = flow.feed(10, lost);
        assert_eq!((estimate.kbps(), state), (expected, Decreasing), "{case}");
    }

    let mut flow = Flow::new(
        LossBasedBweV2Config {
            lower_bound_by_acked_rate_factor: 0.0,
            ..short()
        },
        kbps(600),
    );
    flow.bwe.set_acknowledged_bitrate(kbps(500));
    assert!(flow.feed(2, 2).0 < kbps(500), "the floor is configurable");
}

/// The loss rate counts bytes, so losing the one large packet of ten is a high loss.
#[test]
fn loss_counts_bytes() {
    for (scale, lossy) in [(1, false), (20, true)] {
        let mut flow = Flow::new(short(), kbps(500));
        let mut packets = feedback(flow.now, STEP, 10, 1);
        packets[9].sent_packet.size = DataSize::from_bytes(PACKET * scale);
        let (estimate, _) = flow.update(&packets);
        assert_eq!(estimate < kbps(200), lossy, "{estimate:?}");
    }
}

/// One loss spike among clean feedback is ignored unless the sender had sped up into it. A second
/// spike is not.
#[test]
fn a_lone_loss_spike_is_ignored() {
    for burst in [false, true] {
        let config = LossBasedBweV2Config {
            observation_window_size: 5,
            ..Default::default()
        };
        let mut flow = Flow::new(config, kbps(600));
        flow.delay = kbps(600);
        for _ in 0..4 {
            flow.feed(2, 0);
        }
        let spike = if burst { 5 } else { 2 };
        let state = flow.feed(spike, spike).1;
        assert_eq!(state == Decreasing, burst);
        if !burst {
            assert_eq!(flow.feed(2, 0), (kbps(600), DelayBasedEstimate));
            let (estimate, state) = flow.feed(2, 2);
            assert!(estimate < kbps(600) && state == Decreasing);
        }
    }
}

/// The observations with the least and the most loss are left out of the average, which falls back
/// to all of them where every rate is the same and so neither stands out.
#[test]
fn equal_loss_rates_average_to_themselves() {
    // Each observation as (packets, lost), all sent at one rate
    type Observations = &'static [(usize, usize)];
    let cases: &[(&str, Observations, i64)] = &[
        ("one", &[(40, 20)], 222),
        (
            "equal, the first largest",
            &[(40, 20), (2, 1), (2, 1), (2, 1)],
            222,
        ),
        (
            "equal, the last largest",
            &[(2, 1), (2, 1), (2, 1), (40, 20)],
            222,
        ),
        ("equal in size", &[(2, 1), (2, 1), (2, 1), (2, 1)], 222),
        ("none lost", &[(40, 0), (2, 0), (2, 0), (2, 0)], 1000),
        ("all lost", &[(40, 40), (2, 2), (2, 2), (2, 2)], 105),
        (
            "extremes left out",
            &[(40, 40), (2, 1), (2, 1), (40, 0)],
            222,
        ),
        // Only the first of the tied observations is left out, so newer ones weigh in
        ("tied for least", &[(40, 20), (2, 1), (2, 1), (2, 2)], 222),
        ("tied for most", &[(2, 0), (40, 20), (2, 1), (2, 1)], 222),
        ("both tied", &[(40, 0), (40, 40), (2, 0), (2, 2)], 210),
    ];
    for (case, observations, expected) in cases {
        let config = LossBasedBweV2Config {
            min_num_observations: 1,
            candidate_factors: vec![1.0],
            acked_rate_candidate: false,
            ..Default::default()
        };
        let mut flow = Flow::unfed(config, kbps(1000));
        for &(count, lost) in *observations {
            let span = STEP * count as i64 / 2;
            let packets = feedback(flow.now, span, count, lost);
            flow.now += span;
            flow.update(&packets);
        }
        let cap = flow.bwe.get_instant_upper_bound().min(kbps(1000));
        assert_eq!(cap.kbps(), *expected, "{case}");
    }
}

/// Light loss leaves the estimate free to grow only where configured to prefer bandwidth over it.
#[test]
fn light_loss_weighs_against_bandwidth() {
    for (threshold, hold, expected) in [
        (0.2, false, std::cmp::Ordering::Greater),
        (0.2, true, std::cmp::Ordering::Equal),
        (0.05, true, std::cmp::Ordering::Less),
    ] {
        let config = LossBasedBweV2Config {
            loss_threshold_of_high_bandwidth_preference: threshold,
            not_increase_if_inherent_loss_less_than_average_loss: hold,
            ..short()
        };
        let mut flow = Flow::unfed(config, kbps(600));
        // Sent below the estimate, so the estimate does not explain the loss
        for delay in [600, 5000] {
            flow.delay = kbps(delay);
            let packets = feedback(flow.now, STEP * 9, 10, 1);
            flow.now += STEP * 9;
            flow.update(&packets);
        }
        let estimate = flow.bwe.get_loss_based_result().bandwidth_estimate;
        assert_eq!(estimate.cmp(&kbps(600)), expected, "{estimate:?}");
    }
}

/// Backing off to the acknowledged rate would trust an idle sender's, so in the
/// application-limited region the estimate stays above it.
#[test]
fn an_application_limited_sender_keeps_more_than_it_acknowledges() {
    for in_alr in [false, true] {
        let config = LossBasedBweV2Config {
            instant_upper_bound_bw_balance: kbps(200),
            ..short()
        };
        let mut flow = Flow::unfed(config, kbps(600));
        flow.in_alr = in_alr;
        flow.bwe.set_acknowledged_bitrate(kbps(100));
        let (estimate, _) = flow.feed(2, 2);
        assert_eq!(estimate > kbps(100), in_alr, "{estimate:?}");
        assert!(estimate < kbps(600));
    }
}

/// After a cut the estimate holds, then ramps by a bounded factor of the acknowledged rate, and
/// by a token amount where that is lower still.
#[test]
fn recovery_ramps_from_the_acknowledged_rate() {
    for share in [1.0, 0.9, 0.5] {
        let mut flow = Flow::new(short(), kbps(600));
        flow.delay = kbps(5000);
        flow.bwe.set_acknowledged_bitrate(kbps(300));
        let (cut, state) = flow.feed(2, 2);
        assert_eq!((cut, state), (kbps(300), Decreasing));
        let acked = cut * share;
        flow.bwe.set_acknowledged_bitrate(acked);
        let (held, state) = flow.feed(2, 0);
        assert!(held <= cut && state == Decreasing, "{share}: {held:?}");
        let estimate = flow.recover(IncreaseUsingPadding);
        let least = held + DataRate::from_bits_per_sec(1);
        assert_eq!(estimate, Ord::max(acked * 1.2, least), "{share}");
        // A lower acknowledged rate alone takes nothing back
        flow.bwe.set_acknowledged_bitrate(acked / 2.0);
        assert_eq!(flow.feed(2, 0).0, estimate, "{share}");
        // The whole way back is the acknowledged rate's to grant
        flow.bwe.set_acknowledged_bitrate(kbps(5000));
        assert_eq!(flow.recover(DelayBasedEstimate), kbps(5000), "{share}");
    }
}

/// While the hold lasts, clean feedback raises the estimate only to a higher acknowledged rate,
/// and reaching the delay-based estimate ends it.
#[test]
fn a_hold_ends_early_for_a_better_signal() {
    let config = LossBasedBweV2Config {
        hold_duration_factor: 10.0,
        ..short()
    };
    let mut flow = Flow::new(config.clone(), kbps(2500));
    let (cut, state) = flow.feed(2, 1);
    assert!(cut < kbps(1000) && state == Decreasing);
    flow.bwe.set_acknowledged_bitrate(kbps(1000));
    assert_eq!(flow.feed(2, 1), (kbps(1000), Decreasing));
    assert!(flow.recover(IncreaseUsingPadding) > kbps(1000));

    let mut flow = Flow::new(config, kbps(2500));
    let (cut, _) = flow.feed(2, 1);
    flow.delay = cut + kbps(10);
    flow.feed(2, 0);
    assert_eq!(flow.feed(2, 0), (cut + kbps(10), DelayBasedEstimate));
}

/// Clean feedback after a cut grows the estimate by a bounded factor in each window, even toward
/// a much higher acknowledged rate.
#[test]
fn growth_is_bounded_per_window() {
    let config = LossBasedBweV2Config {
        candidate_factors: vec![100.0, 1.0, 0.5],
        max_increase_factor: 1.5,
        lower_bound_by_acked_rate_factor: 0.0,
        ..short()
    };
    let mut flow = Flow::new(config, kbps(600));
    let (mut last, _) = flow.feed(2, 2);
    flow.bwe.set_acknowledged_bitrate(kbps(5000));
    let mut grew = 0;
    for _ in 0..10 {
        let (estimate, _) = flow.feed(2, 0);
        assert!(estimate <= last * 1.5, "{last:?} to {estimate:?}");
        grew += i32::from(estimate > last);
        last = estimate;
    }
    assert!(grew >= 2, "grew {grew} times to {last:?}");
}

/// Padding that finds nothing within its duration gives up, and loss during it falls back to the
/// acknowledged rate even while application-limited.
#[test]
fn padding_gives_up() {
    let config = LossBasedBweV2Config {
        padding_duration: TimeDelta::from_seconds(1),
        ..short()
    };
    let mut flow = Flow::new(config.clone(), kbps(2500));
    flow.bwe.set_acknowledged_bitrate(kbps(51));
    assert_eq!(flow.feed(2, 2), (kbps(51), Decreasing));
    flow.bwe.set_acknowledged_bitrate(kbps(26));
    let padded = flow.recover(IncreaseUsingPadding);
    let start = flow.now;
    assert_eq!(flow.recover(Decreasing), padded);
    assert_eq!(flow.now - start, TimeDelta::from_millis(1250));

    let mut flow = Flow::new(
        LossBasedBweV2Config {
            instant_upper_bound_bw_balance: kbps(10_000),
            ..config
        },
        kbps(1000),
    );
    flow.in_alr = true;
    while flow.feed(2, 2).1 != Decreasing {}
    assert!(flow.recover(IncreaseUsingPadding) > kbps(900));
    flow.bwe.set_acknowledged_bitrate(kbps(100));
    assert_eq!(flow.feed(2, 2), (kbps(100), Decreasing));
}
