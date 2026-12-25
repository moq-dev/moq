/*
 *  Copyright (c) 2016 The WebRTC project authors. All Rights Reserved.
 *
 *  Use of this source code is governed by a BSD-style license
 *  that can be found in the LICENSE file in the root of the source
 *  tree. An additional intellectual property rights grant can be found
 *  in the file PATENTS.  All contributing project authors may
 *  be found in the AUTHORS file in the root of the source tree.
 */

//! Upstream can run a second detector over audio packets (`WebRTC-Bwe-SeparateAudioPackets`, off
//! by default). QUIC packets carry no media type, so there is one detector.

use crate::gcc::{
    DelayIncreaseDetectorInterface, InterArrivalDelta, TrendlineEstimator,
    TrendlineEstimatorSettings,
    api::{
        transport::{BandwidthUsage, PacketResult, TransportPacketsFeedback},
        units::{DataRate, DataSize, TimeDelta, Timestamp},
    },
    experiments::FieldTrials,
    remote_bitrate_estimator::{AimdRateControl, RateControlInput},
};

pub struct DelayBasedBweResult {
    pub updated: bool,
    pub probe: bool,
    pub target_bitrate: DataRate,
    pub recovered_from_overuse: bool,
    pub delay_detector_state: BandwidthUsage,
}

impl Default for DelayBasedBweResult {
    fn default() -> Self {
        Self {
            updated: false,
            probe: false,
            target_bitrate: DataRate::zero(),
            recovered_from_overuse: false,
            delay_detector_state: BandwidthUsage::Normal,
        }
    }
}

#[derive(Clone)]
pub struct DelayBasedBwe {
    trendline_settings: TrendlineEstimatorSettings,
    video_inter_arrival_delta: InterArrivalDelta,
    video_delay_detector: TrendlineEstimator,

    last_seen_packet: Timestamp,
    rate_control: AimdRateControl,
    prev_bitrate: DataRate,
    prev_state: BandwidthUsage,
}

impl DelayBasedBwe {
    const STREAM_TIME_OUT: TimeDelta = TimeDelta::from_seconds(2);
    const SEND_TIME_GROUP_LENGTH: TimeDelta = TimeDelta::from_millis(5);

    pub fn new(field_trials: &FieldTrials) -> Self {
        Self {
            trendline_settings: field_trials.trendline_estimator_settings.clone(),
            video_delay_detector: TrendlineEstimator::new(
                field_trials.trendline_estimator_settings.clone(),
            ),
            last_seen_packet: Timestamp::minus_infinity(),
            rate_control: AimdRateControl::new(field_trials, true), // send_side
            prev_bitrate: DataRate::zero(),
            prev_state: BandwidthUsage::Normal,

            // Note: Not initialized in C++ but this avoids needing an Option
            video_inter_arrival_delta: InterArrivalDelta::new(Self::SEND_TIME_GROUP_LENGTH),
        }
    }

    fn active_delay_detector_state(&self) -> BandwidthUsage {
        self.video_delay_detector.state()
    }

    /// `packet_feedback_vector` is `msg.sorted_by_receive_time()`, which the caller already has.
    pub fn incoming_packet_feedback_vector(
        &mut self,
        msg: &TransportPacketsFeedback,
        packet_feedback_vector: &[PacketResult],
        acked_bitrate: Option<DataRate>,
        probe_bitrate: Option<DataRate>,
        in_alr: bool,
    ) -> DelayBasedBweResult {
        // TODO(holmer): An empty feedback vector here likely means that
        // all acks were too late and that the send time history had
        // timed out. We should reduce the rate when this occurs.
        if packet_feedback_vector.is_empty() {
            tracing::debug!("Very late feedback received.");
            return DelayBasedBweResult::default();
        }

        let mut delayed_feedback: bool = true;
        let mut recovered_from_overuse: bool = false;
        let mut prev_detector_state: BandwidthUsage = self.active_delay_detector_state();
        for packet_feedback in packet_feedback_vector {
            delayed_feedback = false;
            self.incoming_packet_feedback(packet_feedback, msg.feedback_time);
            if prev_detector_state == BandwidthUsage::Underusing
                && self.active_delay_detector_state() == BandwidthUsage::Normal
            {
                recovered_from_overuse = true;
            }
            prev_detector_state = self.active_delay_detector_state();
        }

        if delayed_feedback {
            // TODO(bugs.webrtc.org/10125): Design a better mechanism to safe-guard
            // against building very large network queues.
            return DelayBasedBweResult::default();
        }
        self.rate_control.set_in_application_limited_region(in_alr);
        self.maybe_update_estimate(
            acked_bitrate,
            probe_bitrate,
            recovered_from_overuse,
            in_alr,
            msg.feedback_time,
        )
    }

    pub fn on_rtt_update(&mut self, avg_rtt: TimeDelta) {
        self.rate_control.set_rtt(avg_rtt);
    }

    pub fn set_start_bitrate(&mut self, start_bitrate: DataRate) {
        tracing::debug!("BWE Setting start bitrate to: {:?}", start_bitrate);
        self.rate_control.set_start_bitrate(start_bitrate);
    }
    pub fn set_min_bitrate(&mut self, min_bitrate: DataRate) {
        // Called from both the configuration thread and the network thread. Shouldn't
        // be called from the network thread in the future.
        self.rate_control.set_min_bitrate(min_bitrate);
    }

    /* unused?
    pub fn trigger_overuse(
        &mut self,
        at_time: Timestamp,
        link_capacity: Option<DataRate>,
    ) -> DataRate {
        let input = RateControlInput::new(BandwidthUsage::Overusing, link_capacity);
        self.rate_control.update(input, at_time)
    }
    */

    pub fn last_estimate(&self) -> DataRate {
        self.prev_bitrate
    }

    pub fn last_state(&self) -> BandwidthUsage {
        self.prev_state
    }

    fn incoming_packet_feedback(&mut self, packet_feedback: &PacketResult, at_time: Timestamp) {
        // Reset if the stream has timed out.
        if self.last_seen_packet.is_infinite()
            || at_time - self.last_seen_packet > Self::STREAM_TIME_OUT
        {
            self.video_inter_arrival_delta = InterArrivalDelta::new(Self::SEND_TIME_GROUP_LENGTH);
            self.video_delay_detector = TrendlineEstimator::new(self.trendline_settings.clone());
        }
        self.last_seen_packet = at_time;

        let packet_size: DataSize = packet_feedback.sent_packet.size;

        let mut send_delta: TimeDelta = TimeDelta::zero();
        let mut recv_delta: TimeDelta = TimeDelta::zero();
        let mut size_delta: i64 = 0;

        let calculated_deltas: bool = self.video_inter_arrival_delta.compute_deltas(
            packet_feedback.sent_packet.send_time,
            packet_feedback.receive_time,
            at_time,
            packet_size.bytes() as usize,
            &mut send_delta,
            &mut recv_delta,
            &mut size_delta,
        );

        self.video_delay_detector.update(
            recv_delta.ms_float(),
            send_delta.ms_float(),
            packet_feedback.sent_packet.send_time.ms(),
            packet_feedback.receive_time.ms(),
            packet_size.bytes() as usize,
            calculated_deltas,
        );
    }

    fn maybe_update_estimate(
        &mut self,
        acked_bitrate: Option<DataRate>,
        probe_bitrate: Option<DataRate>,
        recovered_from_overuse: bool,
        _in_alr: bool,
        at_time: Timestamp,
    ) -> DelayBasedBweResult {
        let mut result = DelayBasedBweResult::default();

        // Currently overusing the bandwidth.
        if self.active_delay_detector_state() == BandwidthUsage::Overusing {
            if let Some(acked_bitrate) = acked_bitrate {
                if self
                    .rate_control
                    .time_to_reduce_further(at_time, acked_bitrate)
                {
                    result.updated = self.update_estimate(
                        at_time,
                        Some(acked_bitrate),
                        &mut result.target_bitrate,
                    );
                }
            } else if self.rate_control.valid_estimate()
                && self.rate_control.initial_time_to_reduce_further(at_time)
            {
                // Overusing before we have a measured acknowledged bitrate. Reduce send
                // rate by 50% every 200 ms.
                // TODO(tschumim): Improve this and/or the acknowledged bitrate estimator
                // so that we (almost) always have a bitrate estimate.
                self.rate_control
                    .set_estimate(self.rate_control.latest_estimate() / 2, at_time);
                result.updated = true;
                result.probe = false;
                result.target_bitrate = self.rate_control.latest_estimate();
            }
        } else if let Some(probe_bitrate) = probe_bitrate {
            result.probe = true;
            result.updated = true;
            self.rate_control.set_estimate(probe_bitrate, at_time);
            result.target_bitrate = self.rate_control.latest_estimate();
        } else {
            result.updated =
                self.update_estimate(at_time, acked_bitrate, &mut result.target_bitrate);
            result.recovered_from_overuse = recovered_from_overuse;
        }
        let detector_state: BandwidthUsage = self.active_delay_detector_state();
        if (result.updated && self.prev_bitrate != result.target_bitrate)
            || detector_state != self.prev_state
        {
            let bitrate: DataRate = if result.updated {
                result.target_bitrate
            } else {
                self.prev_bitrate
            };

            self.prev_bitrate = bitrate;
            self.prev_state = detector_state;
        }

        result.delay_detector_state = detector_state;
        result
    }

    // Updates the current remote rate estimate and returns true if a valid
    // estimate exists.
    fn update_estimate(
        &mut self,
        at_time: Timestamp,
        acked_bitrate: Option<DataRate>,
        target_rate: &mut DataRate,
    ) -> bool {
        let input = RateControlInput::new(self.active_delay_detector_state(), acked_bitrate);
        *target_rate = self.rate_control.update(input, at_time);
        self.rate_control.valid_estimate()
    }
}

#[cfg(test)]
mod test;
