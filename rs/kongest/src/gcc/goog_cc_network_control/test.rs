/*
 *  Copyright (c) 2018 The WebRTC project authors. All Rights Reserved.
 *
 *  Use of this source code is governed by a BSD-style license
 *  that can be found in the LICENSE file in the root of the source
 *  tree. An additional intellectual property rights grant can be found
 *  in the file PATENTS.  All contributing project authors may
 *  be found in the AUTHORS file in the root of the source tree.
 */

use crate::gcc::api::transport::PacketResult;

use super::*;

const INITIAL_BITRATE_KBPS: i64 = 60;
const INITIAL_BITRATE: DataRate = DataRate::from_kilobits_per_sec(INITIAL_BITRATE_KBPS);
const DEFAULT_PACING_RATE: f64 = 1.1;

fn create_packet_result(
    arrival_time: Timestamp,
    send_time: Timestamp,
    payload_size: i64,
    pacing_info: PacedPacketInfo,
) -> PacketResult {
    PacketResult {
        sent_packet: SentPacket {
            send_time,
            size: DataSize::from_bytes(payload_size),
            pacing_info,
            ..Default::default()
        },
        receive_time: arrival_time,
        ambiguous_receive_time: false,
    }
}

// Simulate sending packets and receiving transport feedback during
// `runtime_ms`, then return the final target birate.
fn packet_transmission_and_feedback_block(
    controller: &mut GoogCcNetworkController,
    runtime_ms: i64,
    delay: i64,
    current_time: &mut Timestamp,
) -> Option<DataRate> {
    let mut target_bitrate: Option<DataRate> = None;
    let mut delay_buildup: i64 = 0;
    let start_time_ms: i64 = current_time.ms();
    while current_time.ms() - start_time_ms < runtime_ms {
        const PAYLOAD_SIZE: i64 = 1000;
        let packet: PacketResult = create_packet_result(
            *current_time + TimeDelta::from_millis(delay_buildup),
            *current_time,
            PAYLOAD_SIZE,
            PacedPacketInfo::default(),
        );
        delay_buildup += delay;
        let update = controller.on_sent_packet(packet.sent_packet);
        if let Some(target_rate) = update.target_rate {
            target_bitrate = Some(target_rate.target_rate);
        }
        let feedback = TransportPacketsFeedback {
            feedback_time: packet.receive_time,
            packet_feedbacks: vec![packet],
            ..Default::default()
        };
        let update = controller.on_transport_packets_feedback(&feedback);
        if let Some(target_rate) = update.target_rate {
            target_bitrate = Some(target_rate.target_rate);
        }
        *current_time += TimeDelta::from_millis(50);
        let update = controller.on_process_interval(ProcessInterval {
            at_time: *current_time,
            ..Default::default()
        });
        if let Some(target_rate) = update.target_rate {
            target_bitrate = Some(target_rate.target_rate);
        }
    }
    target_bitrate
}

// Create transport packets feedback with a built-up delay.
fn create_transport_packets_feedback(
    per_packet_network_delay: TimeDelta,
    one_way_delay: TimeDelta,
    send_time: Timestamp,
) -> TransportPacketsFeedback {
    let mut delay_buildup: TimeDelta = one_way_delay;
    const FEEDBACK_SIZE: i64 = 3;
    const PAYLOAD_SIZE: i64 = 1000;
    let mut feedback = TransportPacketsFeedback::default();
    for _ in 0..FEEDBACK_SIZE {
        let packet: PacketResult = create_packet_result(
            /*arrival_time=*/ send_time + delay_buildup,
            send_time,
            PAYLOAD_SIZE,
            PacedPacketInfo::default(),
        );
        delay_buildup += per_packet_network_delay;
        feedback.feedback_time = packet.receive_time + one_way_delay;
        feedback.packet_feedbacks.push(packet);
    }
    feedback
}

fn create_controller(stream_based_config: StreamsConfig) -> GoogCcNetworkController {
    GoogCcNetworkController::new(NetworkControllerConfig {
        constraints: TargetRateConstraints {
            at_time: Timestamp::zero(),
            min_data_rate: Some(DataRate::from_kilobits_per_sec(0)),
            max_data_rate: Some(DataRate::from_kilobits_per_sec(5 * INITIAL_BITRATE_KBPS)),
            starting_rate: Some(DataRate::from_kilobits_per_sec(INITIAL_BITRATE_KBPS)),
        },
        stream_based_config,
        default_pacing_time_window: PacerConfig::DEFAULT_TIME_INTERVAL,
        ..Default::default()
    })
}

fn available(controller: &mut GoogCcNetworkController, at_time: Timestamp) {
    let _ = controller.on_network_availability(NetworkAvailability {
        at_time,
        network_available: true,
    });
}

#[test]
fn initialize_target_rate_on_first_process_interval_after_network_available() {
    let mut controller = create_controller(StreamsConfig::default());
    available(&mut controller, Timestamp::from_millis(123456));
    let update = controller.on_process_interval(ProcessInterval {
        at_time: Timestamp::from_millis(123456),
        ..Default::default()
    });

    assert_eq!(update.target_rate.unwrap().target_rate, INITIAL_BITRATE);
    assert_eq!(
        update.pacer_config.unwrap().data_rate(),
        INITIAL_BITRATE * DEFAULT_PACING_RATE
    );
    assert_eq!(
        update.probe_cluster_configs[0].target_data_rate,
        INITIAL_BITRATE * 3
    );
    assert_eq!(
        update.probe_cluster_configs[1].target_data_rate,
        INITIAL_BITRATE * 5
    );
}

#[test]
fn uses_packet_feedback_pacing_before_and_after_first_feedback() {
    let mut controller = create_controller(StreamsConfig::default());
    available(&mut controller, Timestamp::from_millis(123456));
    let update = controller.on_process_interval(ProcessInterval {
        at_time: Timestamp::from_millis(123456),
        ..Default::default()
    });
    assert_eq!(
        update.pacer_config.unwrap().data_rate(),
        INITIAL_BITRATE * DEFAULT_PACING_RATE
    );

    let feedback_time = Timestamp::from_millis(123457);
    let feedback = TransportPacketsFeedback {
        feedback_time,
        packet_feedbacks: vec![create_packet_result(
            feedback_time,
            feedback_time,
            100,
            PacedPacketInfo::default(),
        )],
        ..Default::default()
    };
    let update = controller.on_transport_packets_feedback(&feedback);
    let pacer_config = update.pacer_config.expect("a pacer config");
    assert!(pacer_config.data_rate() >= INITIAL_BITRATE * DEFAULT_PACING_RATE);
    assert!(
        pacer_config.data_rate()
            < (INITIAL_BITRATE + DataRate::from_kilobits_per_sec(5)) * DEFAULT_PACING_RATE
    );
}

#[test]
fn respects_configured_pacing_factor() {
    let mut controller = create_controller(StreamsConfig {
        pacing_factor: Some(10.0),
        ..Default::default()
    });
    available(&mut controller, Timestamp::from_millis(123456));
    let update = controller.on_process_interval(ProcessInterval {
        at_time: Timestamp::from_millis(123456),
        ..Default::default()
    });
    assert_eq!(
        update.pacer_config.unwrap().data_rate(),
        INITIAL_BITRATE * 10.0
    );

    let feedback_time = Timestamp::from_millis(123457);
    let feedback = TransportPacketsFeedback {
        feedback_time,
        packet_feedbacks: vec![create_packet_result(
            feedback_time,
            feedback_time,
            100,
            PacedPacketInfo::default(),
        )],
        ..Default::default()
    };
    let update = controller.on_transport_packets_feedback(&feedback);
    let pacer_config = update.pacer_config.expect("a pacer config");
    assert!(pacer_config.data_rate() >= INITIAL_BITRATE * 10.0);
    assert!(
        pacer_config.data_rate() < (INITIAL_BITRATE + DataRate::from_kilobits_per_sec(5)) * 10.0
    );
}

#[test]
fn updates_delay_based_estimate() {
    let mut controller = create_controller(StreamsConfig::default());
    const RUN_TIME_MS: i64 = 6000;
    let mut current_time: Timestamp = Timestamp::from_millis(123);
    available(&mut controller, current_time);

    // The test must run and insert packets/feedback long enough that the
    // BWE computes a valid estimate. This is first done in an environment which
    // simulates no bandwidth limitation, and therefore not built-up delay.
    let target_bitrate_before_delay =
        packet_transmission_and_feedback_block(&mut controller, RUN_TIME_MS, 0, &mut current_time)
            .expect("an estimate");

    // Repeat, but this time with a building delay, and make sure that the
    // estimation is adjusted downwards.
    let target_bitrate_after_delay =
        packet_transmission_and_feedback_block(&mut controller, RUN_TIME_MS, 50, &mut current_time)
            .expect("an estimate");
    assert!(target_bitrate_after_delay < target_bitrate_before_delay);
}

#[test]
fn calculates_rtt_from_transport_feedback() {
    let mut controller = create_controller(StreamsConfig::default());
    let current_time: Timestamp = Timestamp::from_millis(123);
    let one_way_delay: TimeDelta = TimeDelta::from_millis(10);

    let feedback: TransportPacketsFeedback = create_transport_packets_feedback(
        /*per_packet_network_delay=*/ TimeDelta::from_millis(50),
        one_way_delay,
        /*send_time=*/ current_time,
    );
    controller.on_transport_packets_feedback(&feedback);
    let _ = controller.on_process_interval(ProcessInterval {
        at_time: feedback.feedback_time,
        ..Default::default()
    });
    // The window spans the feedback's round trip past the queue it allows.
    let round_trip = 2 * one_way_delay + TimeDelta::from_millis(100);
    let queue = TimeDelta::from_millis(350);
    assert_eq!(
        controller.congestion_window(),
        Some(INITIAL_BITRATE * (round_trip + queue))
    );
}

#[test]
fn triggers_target_rate_update_when_bandwidth_limited_changes() {
    let mut controller = create_controller(StreamsConfig::default());
    let mut current_time = Timestamp::from_millis(123456);
    available(&mut controller, current_time);
    let update = controller.on_process_interval(ProcessInterval {
        at_time: current_time,
        ..Default::default()
    });
    assert!(update.target_rate.is_some());

    // Send packet to initialize ALR detector
    let mut sent_packet = SentPacket {
        send_time: current_time,
        size: DataSize::from_bytes(1000),
        ..Default::default()
    };
    let _ = controller.on_sent_packet(sent_packet);

    // Wait 10 seconds without sending any packets (this will make budget ratio
    // accumulate and enter ALR)
    current_time += TimeDelta::from_seconds(10);
    // Send a tiny packet to trigger AlrDetector state change evaluation
    sent_packet.send_time = current_time;
    sent_packet.size = DataSize::from_bytes(1);
    let update = controller.on_sent_packet(sent_packet);
    let alr_detected = update.target_rate.is_some()
        || controller
            .on_process_interval(ProcessInterval {
                at_time: current_time,
                ..Default::default()
            })
            .target_rate
            .is_some();
    assert!(alr_detected);

    // Now send a large burst of packets to leave ALR.
    let mut bandwidth_limited_detected = false;
    for _ in 0..50 {
        current_time += TimeDelta::from_millis(1);
        sent_packet.send_time = current_time;
        sent_packet.size = DataSize::from_bytes(1000);
        let update = controller.on_sent_packet(sent_packet);
        bandwidth_limited_detected |= update.target_rate.is_some();
    }
    if !bandwidth_limited_detected {
        bandwidth_limited_detected = controller
            .on_process_interval(ProcessInterval {
                at_time: current_time,
                ..Default::default()
            })
            .target_rate
            .is_some();
    }
    assert!(bandwidth_limited_detected);
}
