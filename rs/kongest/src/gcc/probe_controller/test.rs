use super::*;

use BandwidthLimitedCause::*;

const START: i64 = 300;
const MAX: i64 = 10_000;
/// No probes. A bare `[]` is ambiguous once another crate compares integers with its own types.
const NONE: [i64; 0] = [];
/// Past the wait for a probe's result
const TIMEOUT: i64 = 1100;

fn rate(bps: i64) -> DataRate {
    DataRate::from_bits_per_sec(bps)
}

fn rates(probes: Vec<ProbeClusterConfig>) -> Vec<i64> {
    probes.iter().map(|p| p.target_data_rate.bps()).collect()
}

/// A controller on a clock. Every call returns the probes it asks for, in bits per second.
struct Probing {
    controller: ProbeController,
    now: Timestamp,
}

impl Probing {
    fn new(config: ProbeControllerConfig) -> Self {
        Self {
            controller: ProbeController::new(config),
            now: Timestamp::zero(),
        }
    }

    /// A controller whose initial probes went out
    fn started(config: ProbeControllerConfig) -> Self {
        let mut probing = Self::new(config);
        probing.available(true);
        assert!(!probing.bitrates(START, MAX).is_empty());
        probing
    }

    /// A controller whose initial probes measured `estimate`, then timed out, at 5s
    fn settled(config: ProbeControllerConfig, estimate: i64) -> Self {
        let mut probing = Self::started(config);
        probing.estimate(estimate);
        assert_eq!(probing.after(5000), NONE);
        probing
    }

    fn available(&mut self, network_available: bool) -> Vec<i64> {
        rates(
            self.controller
                .on_network_availability(NetworkAvailability {
                    at_time: self.now,
                    network_available,
                }),
        )
    }

    fn bitrates(&mut self, start: i64, max: i64) -> Vec<i64> {
        rates(
            self.controller
                .set_bitrates(rate(100), rate(start), rate(max), self.now),
        )
    }

    fn estimate(&mut self, bps: i64) -> Vec<i64> {
        self.limited(bps, DelayBasedLimited)
    }

    fn limited(&mut self, bps: i64, cause: BandwidthLimitedCause) -> Vec<i64> {
        rates(
            self.controller
                .set_estimated_bitrate(rate(bps), cause, self.now),
        )
    }

    fn allocate(&mut self, bps: i64) -> Vec<i64> {
        rates(
            self.controller
                .on_max_total_allocated_bitrate(rate(bps), self.now),
        )
    }

    /// Enters or leaves the application-limited region (ALR).
    fn alr(&mut self, limited: bool) {
        self.controller
            .set_alr_start_time(limited.then_some(self.now));
        if !limited {
            self.controller.set_alr_ended_time(self.now);
        }
    }

    /// Runs the process timer `ms` later.
    fn after(&mut self, ms: i64) -> Vec<i64> {
        self.now += TimeDelta::from_millis(ms);
        rates(self.controller.process(self.now))
    }
}

/// The first probes wait for both a network and a start bitrate, and go out at multiples of it.
#[test]
fn initial_probes_scale_the_start_bitrate() {
    let default = ProbeControllerConfig::default;
    let scaled = |p1, p2| ProbeControllerConfig {
        p1,
        p2,
        ..default()
    };
    for (config, max, expected) in [
        (default(), MAX, &[900, 1800][..]),
        (default(), 1000, &[900, 1000]),
        (scaled(2.0, 3.0), MAX, &[600, 900]),
        (scaled(2.0, 0.0), MAX, &[600]),
    ] {
        let mut probing = Probing::new(config.clone());
        assert_eq!(probing.available(true), NONE);
        assert_eq!(probing.bitrates(START, max), expected);

        let mut probing = Probing::new(config);
        assert_eq!(probing.available(false), NONE);
        assert_eq!(probing.bitrates(START, max), NONE);
        assert_eq!(probing.after(10_000), NONE);
        assert_eq!(probing.available(true), expected);
    }
}

#[test]
fn clusters_carry_the_configured_size() {
    let config = ProbeControllerConfig {
        min_probe_packets_sent: 2,
        min_probe_duration: TimeDelta::from_millis(123),
        ..Default::default()
    };
    for (config, packets, ms) in [(Default::default(), 5, 15), (config, 2, 123)] {
        let mut controller = ProbeController::new(config);
        controller.set_bitrates(rate(100), rate(START), rate(MAX), Timestamp::zero());
        let probes = controller.on_network_availability(NetworkAvailability {
            network_available: true,
            ..Default::default()
        });
        assert_eq!(probes[0].target_probe_count, packets);
        assert_eq!(probes[0].target_duration, TimeDelta::from_millis(ms));
        assert_ne!(probes[0].id, probes[1].id);
    }
}

/// A result near the last probe's rate draws a larger one, until a cap or the wait's timeout.
#[test]
fn exponential_probing_follows_good_results() {
    let mut probing = Probing::started(Default::default());
    assert_eq!(probing.estimate(1000), NONE, "below 0.7 of the last probe");
    assert_eq!(probing.estimate(1800), [3600]);
    assert_eq!(probing.estimate(3600), [7200]);
    assert_eq!(probing.estimate(7200), [MAX]);
    assert_eq!(probing.estimate(MAX), NONE, "the cap is the last probe");

    let mut probing = Probing::started(ProbeControllerConfig {
        step_size: 3.0,
        further_probe_threshold: 0.8,
        ..Default::default()
    });
    assert_eq!(probing.estimate(1400), NONE);
    assert_eq!(probing.estimate(1450), [3 * 1450]);

    let mut probing = Probing::started(Default::default());
    assert_eq!(probing.after(TIMEOUT), NONE);
    assert_eq!(probing.estimate(1800), NONE, "the result came too late");

    let mut probing = Probing::started(Default::default());
    probing.available(false);
    assert_eq!(probing.estimate(1800), NONE, "the network went away");
}

/// A maximum or allocation set while probing caps the next probe, or ends the probing where
/// configured to.
#[test]
fn a_low_ceiling_ends_exponential_probing() {
    for abort_further in [false, true] {
        let config = ProbeControllerConfig {
            abort_further,
            ..Default::default()
        };
        let mut probing = Probing::started(config.clone());
        assert_eq!(probing.allocate(START), NONE);
        let capped = [2 * START];
        let expected = if abort_further { &[][..] } else { &capped };
        assert_eq!(probing.estimate(1800), expected);

        let mut probing = Probing::started(config);
        assert_eq!(probing.bitrates(START, START), NONE);
        let expected = if abort_further { &[][..] } else { &[START] };
        assert_eq!(probing.estimate(1800), expected);
    }
}

#[test]
fn a_higher_maximum_draws_a_probe() {
    for estimate in [START, MAX] {
        let mut probing = Probing::settled(Default::default(), estimate);
        assert_eq!(probing.bitrates(0, MAX), NONE);
        assert_eq!(probing.bitrates(0, MAX + 100), [MAX + 100]);
    }
}

/// A higher allocation probes toward it, at no more than twice the estimate at first.
#[test]
fn a_higher_allocation_draws_probes() {
    let default = ProbeControllerConfig::default;
    let only_alr = || ProbeControllerConfig {
        probe_max_allocation_without_alr: false,
        ..default()
    };
    let never = ProbeControllerConfig {
        probe_max_allocation: false,
        ..default()
    };
    let doubled = ProbeControllerConfig {
        alloc_p1: 2.0,
        alloc_p2: 0.0,
        alloc_current_bwe_limit: 1000.0,
        ..default()
    };
    for (case, config, alr, estimate, allocation, expected) in [
        ("limited", default(), false, START, MAX, &[2 * START][..]),
        ("near", default(), false, 4000, 5000, &[5000, 8000]),
        (
            "at the maximum",
            only_alr(),
            true,
            9999,
            10_001,
            &[MAX, MAX],
        ),
        ("outside ALR", only_alr(), false, 9999, 10_001, &[]),
        ("disabled", never, true, 9999, 10_001, &[]),
        ("configured", doubled, true, START, 4000, &[8000]),
        ("below the estimate", default(), false, 5000, 4000, &[]),
    ] {
        let mut probing = Probing::settled(config, estimate);
        probing.alr(alr);
        assert_eq!(probing.allocate(allocation), expected, "{case}");
        assert_eq!(probing.allocate(allocation), NONE, "{case}: unchanged");
    }

    let mut probing = Probing::settled(Default::default(), START);
    probing.allocate(MAX);
    assert_eq!(probing.estimate(450), [900], "a good result goes further");
    assert_eq!(probing.after(TIMEOUT), NONE);
    assert_eq!(probing.allocate(MAX / 2), NONE, "a lower allocation");
    assert_eq!(probing.allocate(MAX * 3 / 4), [900], "raised again");
}

/// Repeated initial probing sends a longer cluster each second, for five or until an allocation.
#[test]
fn initial_probes_repeat_until_an_allocation() {
    for allocated in [false, true] {
        let mut probing = Probing::new(Default::default());
        probing.controller.enable_repeated_initial_probing(true);
        probing.available(true);
        probing.bitrates(START, MAX);
        for _ in 0..4 {
            assert_eq!(probing.after(1000), NONE);
            probing.now += TimeDelta::from_millis(100);
            let probes = probing.controller.process(probing.now);
            assert_eq!(probes[0].target_duration, TimeDelta::from_millis(100));
            assert_eq!(probes[0].min_probe_delta, TimeDelta::from_millis(20));
            assert_eq!(rates(probes), [3 * START]);
            if allocated {
                probing.allocate(100);
                break;
            }
        }
        assert_eq!(probing.after(TIMEOUT), NONE);
    }
}

/// Recovering from a large drop probes at 85% of the estimate before it, only while recent and in
/// or just out of the application-limited region.
#[test]
fn a_large_drop_draws_a_requested_probe() {
    for (case, dropped, alr, wait, expected) in [
        ("in ALR", 250, true, 0, &[425][..]),
        ("just out of ALR", 250, false, 2999, &[425]),
        ("long out of ALR", 250, false, 3001, &[]),
        ("an old drop", 250, true, 5001, &[]),
        ("a small drop", 400, true, 0, &[]),
    ] {
        let mut probing = Probing::settled(Default::default(), 500);
        probing.after(1);
        probing.estimate(dropped);
        probing.alr(alr);
        probing.now += TimeDelta::from_millis(wait);
        let probes = rates(probing.controller.request_probe(probing.now));
        assert_eq!(probes, expected, "{case}");
        let again = rates(probing.controller.request_probe(probing.now));
        assert_eq!(again, NONE, "{case}: asked again");
    }
}

/// An application-limited sender probes at twice its estimate every five seconds, unless a cause
/// that a probe would worsen limits it.
#[test]
fn periodic_probes_while_application_limited() {
    for (cause, expected) in [
        (DelayBasedLimited, &[1000][..]),
        (LossLimitedBweIncreasing, &[750]),
        (LossLimitedBwe, &[]),
        (DelayBasedLimitedDelayIncreased, &[]),
        (RttBasedBackOffHighRtt, &[]),
    ] {
        let mut probing = Probing::settled(Default::default(), START);
        probing.controller.enable_periodic_alr_probing(true);
        probing.limited(500, cause);
        assert_eq!(probing.after(10_000), NONE, "{cause:?}: outside ALR");
        probing.alr(true);
        assert_eq!(probing.after(4999), NONE, "{cause:?}");
        assert_eq!(probing.after(1), expected, "{cause:?}");
        assert_eq!(probing.after(4999), NONE, "{cause:?}");
        assert_eq!(probing.after(1), expected, "{cause:?}");
    }
}

/// The allocation caps a periodic probe at twice it, and still does after a reset. The reset
/// forgets the bitrates, and nothing probes until they are set again.
#[test]
fn an_allocation_caps_periodic_probes() {
    let mut probing = Probing::settled(Default::default(), 1000);
    probing.controller.enable_periodic_alr_probing(true);
    probing.alr(true);
    assert_eq!(probing.allocate(900), NONE);
    assert_eq!(probing.after(5000), [1800]);
    assert_eq!(probing.allocate(0), NONE);
    assert_eq!(probing.after(5000), [2000]);

    probing.allocate(100);
    probing.controller.reset(probing.now);
    assert_eq!(probing.after(10_000), NONE);
    assert_eq!(probing.bitrates(START, MAX), [200, 200]);
}

/// Configured to, an estimate already near the ceiling draws no probe until the ceiling rises.
#[test]
fn an_estimate_near_its_ceiling_needs_no_probe() {
    let near = |skip_if_est_larger_than_fraction_of_max| ProbeControllerConfig {
        skip_if_est_larger_than_fraction_of_max,
        ..Default::default()
    };
    let mut probing = Probing::settled(near(0.9), 9500);
    probing.controller.enable_periodic_alr_probing(true);
    probing.alr(true);
    assert_eq!(probing.after(10_000), NONE);
    assert_eq!(probing.bitrates(0, 2 * MAX), [2 * MAX]);

    let mut probing = Probing::settled(near(1.0), 5000);
    probing.controller.enable_periodic_alr_probing(true);
    probing.alr(true);
    assert_eq!(probing.allocate(4999), NONE);
    assert_eq!(probing.after(10_000), NONE);
    assert_eq!(probing.allocate(5001), [5001, 10_000]);
}
