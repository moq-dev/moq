/*
 *  Copyright (c) 2016 The WebRTC project authors. All Rights Reserved.
 *
 *  Use of this source code is governed by a BSD-style license
 *  that can be found in the LICENSE file in the root of the source
 *  tree. An additional intellectual property rights grant can be found
 *  in the file PATENTS.  All contributing project authors may
 *  be found in the AUTHORS file in the root of the source tree.
 */

use crate::gcc::api::{
    transport::{NetworkAvailability, ProbeClusterConfig},
    units::{DataRate, TimeDelta, Timestamp},
};

// NOTE: These have been renamed to match the field trials.
// WebRTC-Bwe-ProbingConfiguration
#[derive(Debug, Clone)]
pub struct ProbeControllerConfig {
    // These parameters configure the initial probes. First we send one or two
    // probes of sizes p1 * self.start_bitrate and p2 * self.start_bitrate.
    // Then whenever we get a bitrate estimate of at least further_probe_threshold
    // times the size of the last sent probe we'll send another one of size
    // step_size times the new estimate.
    pub p1: f64,
    pub p2: f64,
    pub step_size: f64,
    pub further_probe_threshold: f64,
    pub abort_further: bool,
    // Duration of time from the first initial probe where repeated initial probes
    // are sent if repeated initial probing is enabled.
    pub initial_probing: TimeDelta,
    // The minimum probing duration of an individual probe during
    // the repeated_initial_probing_time_period.
    pub initial_probe_duration: TimeDelta,
    // Delta time between sent bursts of packets in a probe during
    // the repeated_initial_probing_time_period.
    pub initial_min_probe_delta: TimeDelta,
    // Configures how often we send ALR probes and how big they are.
    pub alr_interval: TimeDelta,
    pub alr_scale: f64,

    // Configures the probes emitted by changed to the allocated bitrate.
    pub probe_max_allocation: bool,
    pub probe_max_allocation_without_alr: bool,
    pub alloc_p1: f64,
    pub alloc_p2: f64,
    pub alloc_current_bwe_limit: f64,

    // The minimum number probing packets used.
    pub min_probe_packets_sent: i32,
    // The minimum probing duration.
    pub min_probe_duration: TimeDelta,
    // Delta time between sent bursts of packets in a probe.
    pub min_probe_delta: TimeDelta,
    pub loss_limited_scale: f64,
    // Don't send a probe if min(estimate, network state estimate) is larger than
    // this fraction of the set max or max allocated bitrate.
    pub skip_if_est_larger_than_fraction_of_max: f64,
    // Scale factor of the max allocated bitrate. Used when deciding if a probe
    // can be skiped due to that the estimate is already high enough.
    pub skip_max_allocated_scale: f64,
}

impl Default for ProbeControllerConfig {
    fn default() -> Self {
        Self {
            p1: 3.0,
            p2: 6.0,
            step_size: 2.0,
            further_probe_threshold: 0.7,
            abort_further: false,
            initial_probing: TimeDelta::from_seconds(5),
            initial_probe_duration: TimeDelta::from_millis(100),
            initial_min_probe_delta: TimeDelta::from_millis(20),
            alr_interval: TimeDelta::from_seconds(5),
            alr_scale: 2.0,
            probe_max_allocation: true,
            probe_max_allocation_without_alr: true,
            alloc_p1: 1.0,
            alloc_p2: 2.0,
            alloc_current_bwe_limit: 2.0,
            min_probe_packets_sent: 5,
            min_probe_duration: TimeDelta::from_millis(15),
            min_probe_delta: TimeDelta::from_millis(2),
            loss_limited_scale: 1.5,
            skip_if_est_larger_than_fraction_of_max: 0.0,
            skip_max_allocated_scale: 1.0,
        }
    }
}

// Reason that bandwidth estimate is limited. Bandwidth estimate can be limited
// by either delay based bwe, or loss based bwe when it increases/decreases the
// estimate.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum BandwidthLimitedCause {
    LossLimitedBweIncreasing = 0,
    LossLimitedBwe = 1,
    DelayBasedLimited = 2,
    DelayBasedLimitedDelayIncreased = 3,
    RttBasedBackOffHighRtt = 4,
}

#[derive(Clone)]
enum State {
    // Initial state where no probing has been triggered yet.
    Init,
    // Waiting for probing results to continue further probing.
    WaitingForProbingResult,
    // Probing is complete.
    ProbingComplete,
}

// This class controls initiation of probing to estimate initial channel
// capacity. There is also support for probing during a session when max
// bitrate is adjusted by an application.
#[derive(Clone)]
pub struct ProbeController {
    network_available: bool,
    repeated_initial_probing_enabled: bool,
    last_allowed_repeated_initial_probe: Timestamp,
    bandwidth_limited_cause: BandwidthLimitedCause,
    state: State,
    min_bitrate_to_probe_further: DataRate,
    time_last_probing_initiated: Timestamp,
    estimated_bitrate: DataRate,
    start_bitrate: DataRate,
    max_bitrate: DataRate,
    last_bwe_drop_probing_time: Timestamp,
    alr_start_time: Option<Timestamp>,
    alr_end_time: Option<Timestamp>,
    enable_periodic_alr_probing: bool,
    time_of_last_large_drop: Timestamp,
    bitrate_before_last_large_drop: DataRate,
    max_total_allocated_bitrate: DataRate,

    in_rapid_recovery_experiment: bool,
    next_probe_cluster_id: i32,

    config: ProbeControllerConfig,
}

impl Default for ProbeController {
    fn default() -> Self {
        let mut this = Self {
            network_available: false,
            state: State::Init,
            min_bitrate_to_probe_further: DataRate::plus_infinity(),
            time_last_probing_initiated: Timestamp::minus_infinity(),
            estimated_bitrate: DataRate::zero(),
            start_bitrate: DataRate::zero(),
            max_bitrate: DataRate::plus_infinity(),
            last_bwe_drop_probing_time: Timestamp::zero(),
            alr_start_time: None,
            alr_end_time: None,
            enable_periodic_alr_probing: false,
            time_of_last_large_drop: Timestamp::minus_infinity(),
            bitrate_before_last_large_drop: DataRate::zero(),
            max_total_allocated_bitrate: DataRate::zero(),
            in_rapid_recovery_experiment: false,
            next_probe_cluster_id: 1,
            config: ProbeControllerConfig::default(),
            repeated_initial_probing_enabled: false,
            last_allowed_repeated_initial_probe: Timestamp::minus_infinity(),
            bandwidth_limited_cause: BandwidthLimitedCause::DelayBasedLimited,
        };
        this.reset(Timestamp::zero());
        this
    }
}

impl ProbeController {
    // the measured results back.
    const MAX_WAITING_TIME_FOR_PROBING_RESULT: TimeDelta = TimeDelta::from_seconds(1);

    // Default probing bitrate limit. Applied only when the application didn't
    // specify max bitrate.
    const DEFAULT_MAX_PROBING_BITRATE: DataRate = DataRate::from_kilobits_per_sec(5000);

    // If the bitrate drops to a factor `kBitrateDropThreshold` or lower
    // and we recover within `kBitrateDropTimeoutMs`, then we'll send
    // a probe at a fraction `kProbeFractionAfterDrop` of the original bitrate.
    const BITRATE_DROP_THRESHOLD: f64 = 0.66;
    const BITRATE_DROP_TIMEOUT: TimeDelta = TimeDelta::from_seconds(5);
    const PROBE_FRACTION_AFTER_DROP: f64 = 0.85;

    // Timeout for probing after leaving ALR. If the bitrate drops significantly,
    // (as determined by the delay based estimator) and we leave ALR, then we will
    // send a probe if we recover within `kLeftAlrTimeoutMs` ms.
    const ALR_ENDED_TIMEOUT: TimeDelta = TimeDelta::from_seconds(3);

    // The expected uncertainty of probe result (as a fraction of the target probe
    // This is a limit on how often probing can be done when there is a BW
    // drop detected in ALR.
    const MIN_TIME_BETWEEN_ALR_PROBES: TimeDelta = TimeDelta::from_seconds(5);

    // bitrate). Used to avoid probing if the probe bitrate is close to our current
    // estimate.
    const PROBE_UNCERTAINTY: f64 = 0.05;

    pub fn new(config: ProbeControllerConfig) -> Self {
        Self {
            config,
            ..Default::default()
        }
    }

    pub fn set_bitrates(
        &mut self,
        min_bitrate: DataRate,
        start_bitrate: DataRate,
        max_bitrate: DataRate,
        at_time: Timestamp,
    ) -> Vec<ProbeClusterConfig> {
        if start_bitrate > DataRate::zero() {
            self.start_bitrate = start_bitrate;
            self.estimated_bitrate = start_bitrate;
        } else if self.start_bitrate.is_zero() {
            self.start_bitrate = min_bitrate;
        }

        // The reason we use the variable `old_max_bitrate_pbs` is because we
        // need to set `max_bitrate_` before we call InitiateProbing.
        let old_max_bitrate: DataRate = self.max_bitrate;
        self.max_bitrate = if max_bitrate.is_finite() {
            max_bitrate
        } else {
            Self::DEFAULT_MAX_PROBING_BITRATE
        };

        match self.state {
            State::Init => {
                if self.network_available {
                    return self.initiate_exponential_probing(at_time);
                }
            }
            State::WaitingForProbingResult => (),
            State::ProbingComplete => {
                // If the new max bitrate is higher than both the old max bitrate and the
                // estimate then initiate probing.
                if !self.estimated_bitrate.is_zero()
                    && old_max_bitrate < self.max_bitrate
                    && self.estimated_bitrate < self.max_bitrate
                {
                    return self.initiate_probing(at_time, &[self.max_bitrate], false);
                }
            }
        }
        vec![]
    }

    // The total bitrate, as opposed to the max bitrate, is the sum of the
    // configured bitrates for all active streams.

    pub fn on_max_total_allocated_bitrate(
        &mut self,
        max_total_allocated_bitrate: DataRate,
        at_time: Timestamp,
    ) -> Vec<ProbeClusterConfig> {
        let in_alr: bool = self.alr_start_time.is_some();
        let allow_allocation_probe: bool = in_alr || self.config.probe_max_allocation_without_alr;
        if self.config.probe_max_allocation
            && matches!(self.state, State::ProbingComplete)
            && max_total_allocated_bitrate > self.max_total_allocated_bitrate
            && self.estimated_bitrate < self.max_bitrate
            && self.estimated_bitrate < max_total_allocated_bitrate
            && allow_allocation_probe
        {
            self.max_total_allocated_bitrate = max_total_allocated_bitrate;

            if self.config.alloc_p1 == 0.0 {
                return vec![];
            }

            let mut first_probe_rate: DataRate = max_total_allocated_bitrate * self.config.alloc_p1;
            let current_bwe_limit: DataRate =
                self.config.alloc_current_bwe_limit * self.estimated_bitrate;
            let mut limited_by_current_bwe: bool = current_bwe_limit < first_probe_rate;
            if limited_by_current_bwe {
                first_probe_rate = current_bwe_limit;
            }

            let mut probes: Vec<DataRate> = vec![first_probe_rate];
            if self.config.alloc_p2 > 0.0 && !limited_by_current_bwe {
                let mut second_probe_rate: DataRate =
                    max_total_allocated_bitrate * self.config.alloc_p2;
                limited_by_current_bwe = current_bwe_limit < second_probe_rate;
                if limited_by_current_bwe {
                    second_probe_rate = current_bwe_limit;
                }
                if second_probe_rate > first_probe_rate {
                    probes.push(second_probe_rate);
                }
            }

            let allow_further_probing: bool = limited_by_current_bwe;

            return self.initiate_probing(at_time, &probes, allow_further_probing);
        }
        if !max_total_allocated_bitrate.is_zero() {
            self.last_allowed_repeated_initial_probe = at_time;
        }

        self.max_total_allocated_bitrate = max_total_allocated_bitrate;
        vec![]
    }

    pub fn on_network_availability(&mut self, msg: NetworkAvailability) -> Vec<ProbeClusterConfig> {
        self.network_available = msg.network_available;

        if !self.network_available && matches!(self.state, State::WaitingForProbingResult) {
            self.state = State::ProbingComplete;
            self.min_bitrate_to_probe_further = DataRate::plus_infinity();
        }

        if self.network_available
            && matches!(self.state, State::Init)
            && !self.start_bitrate.is_zero()
        {
            return self.initiate_exponential_probing(msg.at_time);
        }
        vec![]
    }

    pub fn set_estimated_bitrate(
        &mut self,
        bitrate: DataRate,
        bandwidth_limited_cause: BandwidthLimitedCause,
        at_time: Timestamp,
    ) -> Vec<ProbeClusterConfig> {
        self.bandwidth_limited_cause = bandwidth_limited_cause;
        if bitrate < Self::BITRATE_DROP_THRESHOLD * self.estimated_bitrate {
            self.time_of_last_large_drop = at_time;
            self.bitrate_before_last_large_drop = self.estimated_bitrate;
        }
        self.estimated_bitrate = bitrate;

        if matches!(self.state, State::WaitingForProbingResult) {
            // Continue probing if probing results indicate channel has greater
            // capacity unless we already reached the needed bitrate.
            if self.config.abort_further
                && (bitrate > self.max_bitrate
                    || (!self.max_total_allocated_bitrate.is_zero()
                        && bitrate > 2 * self.max_total_allocated_bitrate))
            {
                // No need to continue probing.
                self.min_bitrate_to_probe_further = DataRate::plus_infinity();
            }
            tracing::debug!(
                "Measured bitrate: {:?} Minimum to probe further: {:?}",
                bitrate,
                self.min_bitrate_to_probe_further,
            );

            if bitrate > self.min_bitrate_to_probe_further {
                return self.initiate_probing(at_time, &[self.config.step_size * bitrate], true);
            }
        }
        vec![]
    }

    pub fn enable_periodic_alr_probing(&mut self, enable: bool) {
        self.enable_periodic_alr_probing = enable;
    }

    // Probes are sent periodically every 1s during the first 5s after the network
    // becomes available or until OnMaxTotalAllocatedBitrate is invoked with a
    // none zero max_total_allocated_bitrate (there are active streams being
    // sent.) Probe rate is up to max configured bitrate configured via
    // SetBitrates.
    pub fn enable_repeated_initial_probing(&mut self, enable: bool) {
        self.repeated_initial_probing_enabled = enable;
    }

    pub fn set_alr_start_time(&mut self, alr_start_time: Option<Timestamp>) {
        self.alr_start_time = alr_start_time;
    }
    pub fn set_alr_ended_time(&mut self, alr_end_time: Timestamp) {
        self.alr_end_time = Some(alr_end_time);
    }

    pub fn request_probe(&mut self, at_time: Timestamp) -> Vec<ProbeClusterConfig> {
        // Called once we have returned to normal state after a large drop in
        // estimated bandwidth. The current response is to initiate a single probe
        // session (if not already probing) at the previous bitrate.
        //
        // If the probe session fails, the assumption is that this drop was a
        // real one from a competing flow or a network change.
        let in_alr: bool = self.alr_start_time.is_some();
        let alr_ended_recently: bool = match self.alr_end_time {
            Some(alr_end_time) => at_time - alr_end_time < Self::ALR_ENDED_TIMEOUT,
            _ => false,
        };

        if (in_alr || alr_ended_recently || self.in_rapid_recovery_experiment)
            && matches!(self.state, State::ProbingComplete)
        {
            let suggested_probe: DataRate =
                Self::PROBE_FRACTION_AFTER_DROP * self.bitrate_before_last_large_drop;
            let min_expected_probe_result: DataRate =
                (1.0 - Self::PROBE_UNCERTAINTY) * suggested_probe;
            let time_since_drop: TimeDelta = at_time - self.time_of_last_large_drop;
            let time_since_probe: TimeDelta = at_time - self.last_bwe_drop_probing_time;
            if min_expected_probe_result > self.estimated_bitrate
                && time_since_drop < Self::BITRATE_DROP_TIMEOUT
                && time_since_probe > Self::MIN_TIME_BETWEEN_ALR_PROBES
            {
                tracing::debug!("Detected big bandwidth drop, start probing.");
                // Track how often we probe in response to bandwidth drop in ALR.
                self.last_bwe_drop_probing_time = at_time;
                return self.initiate_probing(at_time, &[suggested_probe], false);
            }
        }
        vec![]
    }

    // Resets the ProbeController to a state equivalent to as if it was just
    // created EXCEPT for configuration settings like
    // `enable_periodic_alr_probing_` `network_available_` and
    // `max_total_allocated_bitrate_`.
    pub fn reset(&mut self, at_time: Timestamp) {
        self.bandwidth_limited_cause = BandwidthLimitedCause::DelayBasedLimited;
        self.state = State::Init;
        self.min_bitrate_to_probe_further = DataRate::plus_infinity();
        self.time_last_probing_initiated = Timestamp::zero();
        self.estimated_bitrate = DataRate::zero();
        self.start_bitrate = DataRate::zero();
        self.max_bitrate = Self::DEFAULT_MAX_PROBING_BITRATE;
        let now: Timestamp = at_time;
        self.last_bwe_drop_probing_time = now;
        self.alr_end_time.take();
        self.time_of_last_large_drop = now;
        self.bitrate_before_last_large_drop = DataRate::zero();
    }

    pub fn process(&mut self, at_time: Timestamp) -> Vec<ProbeClusterConfig> {
        if at_time - self.time_last_probing_initiated > Self::MAX_WAITING_TIME_FOR_PROBING_RESULT
            && matches!(self.state, State::WaitingForProbingResult)
        {
            tracing::debug!("WaitingForProbingResult: timeout");
            self.update_state(State::ProbingComplete);
        }
        if self.estimated_bitrate.is_zero() || !matches!(self.state, State::ProbingComplete) {
            return vec![];
        }
        if self.time_for_next_repeated_initial_probe(at_time) {
            return self.initiate_probing(
                at_time,
                &[self.estimated_bitrate * self.config.p1],
                true,
            );
        }
        if self.time_for_alr_probe(at_time) {
            return self.initiate_probing(
                at_time,
                &[self.estimated_bitrate * self.config.alr_scale],
                true,
            );
        }
        vec![]
    }

    fn update_state(&mut self, new_state: State) {
        match new_state {
            State::Init => {
                self.state = State::Init;
            }
            State::WaitingForProbingResult => {
                self.state = State::WaitingForProbingResult;
            }
            State::ProbingComplete => {
                self.state = State::ProbingComplete;
                self.min_bitrate_to_probe_further = DataRate::plus_infinity();
            }
        }
    }
    fn initiate_exponential_probing(&mut self, at_time: Timestamp) -> Vec<ProbeClusterConfig> {
        assert!(self.network_available);
        assert!(matches!(self.state, State::Init));
        assert!(self.start_bitrate > DataRate::zero());

        // When probing at 1.8 Mbps ( 6x 300), this represents a threshold of
        // 1.2 Mbps to continue probing.
        let mut probes: Vec<DataRate> = vec![self.config.p1 * self.start_bitrate];
        if self.config.p2 > 0.0 {
            probes.push(self.config.p2 * self.start_bitrate);
        }

        if self.repeated_initial_probing_enabled && self.max_total_allocated_bitrate.is_zero() {
            self.last_allowed_repeated_initial_probe = at_time + self.config.initial_probing;
            tracing::debug!(
                "Repeated initial probing enabled, last allowed probe: {:?} now: {:?}",
                self.last_allowed_repeated_initial_probe,
                at_time
            );
        }

        self.initiate_probing(at_time, &probes, true)
    }
    fn initiate_probing(
        &mut self,
        now: Timestamp,
        bitrates_to_probe: &[DataRate],
        mut probe_further: bool,
    ) -> Vec<ProbeClusterConfig> {
        if self.config.skip_if_est_larger_than_fraction_of_max > 0.0 {
            let max_probe_rate: DataRate = if self.max_total_allocated_bitrate.is_zero() {
                self.max_bitrate
            } else {
                std::cmp::min(
                    self.config.skip_max_allocated_scale * self.max_total_allocated_bitrate,
                    self.max_bitrate,
                )
            };
            if self.estimated_bitrate
                > self.config.skip_if_est_larger_than_fraction_of_max * max_probe_rate
            {
                self.update_state(State::ProbingComplete);
                return vec![];
            }
        }

        let mut max_probe_bitrate: DataRate = self.max_bitrate;
        if self.max_total_allocated_bitrate > DataRate::zero() {
            // If a max allocated bitrate has been configured, allow probing up to 2x
            // that rate. This allows some overhead to account for bursty streams,
            // which otherwise would have to ramp up when the overshoot is already in
            // progress.
            // It also avoids minor quality reduction caused by probes often being
            // received at slightly less than the target probe bitrate.
            max_probe_bitrate =
                std::cmp::min(max_probe_bitrate, self.max_total_allocated_bitrate * 2);
        }

        match self.bandwidth_limited_cause {
            BandwidthLimitedCause::RttBasedBackOffHighRtt
            | BandwidthLimitedCause::DelayBasedLimitedDelayIncreased
            | BandwidthLimitedCause::LossLimitedBwe => {
                tracing::debug!(
                    "Not sending probe in bandwidth limited state. {:?}",
                    self.bandwidth_limited_cause
                );
                return vec![];
            }
            BandwidthLimitedCause::LossLimitedBweIncreasing => {
                max_probe_bitrate = std::cmp::min(
                    max_probe_bitrate,
                    self.estimated_bitrate * self.config.loss_limited_scale,
                );
            }
            _ => (),
        };

        let mut pending_probes: Vec<ProbeClusterConfig> = vec![];
        for mut bitrate in bitrates_to_probe.iter().cloned() {
            assert!(!bitrate.is_zero());
            if bitrate >= max_probe_bitrate {
                bitrate = max_probe_bitrate;
                probe_further = false;
            }
            pending_probes.push(self.create_probe_cluster_config(now, bitrate));
        }
        self.time_last_probing_initiated = now;
        if probe_further {
            self.update_state(State::WaitingForProbingResult);
            // Dont expect probe results to be larger than a fraction of the actual
            // probe rate.
            self.min_bitrate_to_probe_further = pending_probes.last().unwrap().target_data_rate
                * self.config.further_probe_threshold;
        } else {
            self.update_state(State::ProbingComplete);
        }
        pending_probes
    }
    fn time_for_alr_probe(&self, at_time: Timestamp) -> bool {
        if let Some(alr_start_time) = self.alr_start_time
            && self.enable_periodic_alr_probing
        {
            let next_probe_time: Timestamp =
                std::cmp::max(alr_start_time, self.time_last_probing_initiated)
                    + self.config.alr_interval;
            return at_time >= next_probe_time;
        }
        false
    }
    fn time_for_next_repeated_initial_probe(&self, at_time: Timestamp) -> bool {
        if !matches!(self.state, State::WaitingForProbingResult)
            && self.last_allowed_repeated_initial_probe > at_time
        {
            let next_probe_time: Timestamp =
                self.time_last_probing_initiated + Self::MAX_WAITING_TIME_FOR_PROBING_RESULT;
            if at_time >= next_probe_time {
                return true;
            }
        }
        false
    }
    fn create_probe_cluster_config(
        &mut self,
        at_time: Timestamp,
        bitrate: DataRate,
    ) -> ProbeClusterConfig {
        let mut config = ProbeClusterConfig {
            id: self.next_probe_cluster_id,
            at_time,
            target_data_rate: bitrate,
            target_probe_count: self.config.min_probe_packets_sent,
            ..Default::default()
        };

        self.next_probe_cluster_id += 1;

        if at_time < self.last_allowed_repeated_initial_probe {
            config.target_duration = self.config.initial_probe_duration;
            config.min_probe_delta = self.config.initial_min_probe_delta;
        } else {
            config.target_duration = self.config.min_probe_duration;
            config.min_probe_delta = self.config.min_probe_delta;
        }

        config
    }
}

#[cfg(test)]
mod test;
