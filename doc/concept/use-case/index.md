---
title: Use Cases
description: Where MoQ fits, what it replaces, and where to start building
---

# Use Cases

The same relay can carry a robot's cameras, a voice AI agent, a video call, and a million-viewer broadcast. Each subscriber chooses which tracks to receive and how much to buffer.

[Compare MoQ, WebRTC, and LL-HLS](/concept/use-case/compare) by latency, delivery cost, device support, and DRM.

| Use case | Replaces | Why MoQ fits |
| --- | --- | --- |
| [Robotics](/concept/use-case/robotics) | WebRTC, custom UDP, ROS bridges | Pull-based multi-camera uplinks, control/telemetry priority over video, and per-subscriber latency budgets. |
| [Voice and video AI](/concept/use-case/ai) | WebRTC, WebSockets | Tunable reliability, faster-than-real-time bursts, on-demand inference, and media + prompts on one connection. |
| [Interactive live video](/concept/use-case/interactive) | WebRTC, WebSockets | Live auctions, betting, and shopping with sub-second video and synchronized data tracks on one session. |
| [Conferencing](/concept/use-case/conferencing) | WebRTC | Bidirectional media on one session, full browser pipeline control, no SDP/TURN, and CDN-scale fan-out. |
| [Distribution](/concept/use-case/distribution) | HLS, DASH | Sub-second to lean-back delivery over the same relay fan-out, with each viewer picking its buffer. |
| [Contribution](/concept/use-case/contribution) | RTMP, SRT | Pull-based ingest, optional on-demand encoding, QUIC congestion control, and identity-based failover. |
| [IP camera dashboards](/concept/use-case/cameras) | Continuous WAN uploads | Keep RTSP on the LAN and pull only the cameras and renditions viewers actually open. |
