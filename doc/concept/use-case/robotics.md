---
title: Robotics and Teleoperation
description: Multi-camera uplinks, priority-ordered telemetry and controls, and per-subscriber latency budgets over MoQ
---

# Robotics and Teleoperation

Robots and drones carry multiple cameras, lidar, telemetry, and control loops over unpredictable cellular, Wi-Fi, and satellite links. MoQ puts all of them on one QUIC connection with explicit priorities and pull-based delivery.

## Why MoQ fits

- **Pull-based cameras.** A robot can advertise six 4K cameras and upload none of them until an operator, safety monitor, or model subscribes. Switching views or zooming in starts pulling that track on demand instead of saturating the uplink continuously.
- **Priority over congestion.** Every subscription carries a priority, and each group rides its own QUIC stream. Subscribe to controls and telemetry above the media (audio defaults to 80, video to 60, and your own tracks to 0) and they preempt it under cellular or Starlink congestion, while stale video groups drop instead of queuing behind lost packets.
- **Different latency budgets, one uplink.** An operator subscribes at 100 ms, a cloud perception model buffers 1 s for cleaner frames, and an archive worker records everything still cached to object storage, all from the same relay fan-out without duplicating robot bandwidth.
- **One timeline across media and telemetry.** Publish telemetry on timed tracks and stamp it from the same clock as the video, and operators and replay tools can align each sensor reading with its video frame. A live console must also wait out the video's playout delay.
- **Failover across links.** Combine multiple uplinks or edge relays via [clustering](/bin/relay/cluster) and [publisher identities](/concept/identity) so handoffs survive dead zones.

## How to build it

- **On the robot**: publish camera tracks with [`moq-video`](/lib/rs/moq-video) (hardware NVENC/VA-API/VideoToolbox encoding) or [`moq import capture`](/bin/cli#capture), and publish telemetry or receive commands with [`moq-net`](/lib/rs/moq-net) or [`moq-json`](/lib/rs/moq-json) (or [C++](/lib/cpp/) / [Python](/lib/py/) bindings for ROS stacks).
- **In the operator console**: watch cameras with [`<moq-watch>`](/lib/js/watch) (`delay="instant"` or a tight fixed delay) and send controls on a sibling track over the same [`@moq/net`](/lib/js/net) session.
- **Archive & auth**: record sessions to S3/GCS/Azure with [`moq export archive`](/bin/cli#archive) and lock down per-robot publish/subscribe prefixes with [Authentication](/guide/auth).
- **Reference demo**: [`demo/carla`](/bin/demo#carla) demonstrates GPU-resident on-demand encoding, multi-operator steering controls, and live telemetry over MoQ.
