---
title: Use Cases
description: Where MoQ fits, what it replaces, and where to start building
---

# Use Cases

The same relay can carry a million-viewer broadcast, a video call, an interactive live stream, and a voice AI agent. Each subscriber chooses which tracks to receive and how much to buffer.

[Compare MoQ, WebRTC, and LL-HLS](/concept/use-case/compare) by latency, delivery cost, device support, and DRM.

| Use case | Replaces | Why MoQ fits |
| --- | --- | --- |
| [Distribution](/concept/use-case/distribution) | HLS, DASH | Sub-second to lean-back delivery over the same relay fan-out, with each viewer picking its buffer. |
| [Conferencing](/concept/use-case/conferencing) | WebRTC | Bidirectional media on one session, full browser pipeline control, no SDP/TURN, and CDN-scale fan-out. |
| [Contribution](/concept/use-case/contribution) | RTMP, SRT | Pull-based ingest, optional on-demand encoding, QUIC congestion control, and identity-based failover. |
| [Interactive live video](/concept/use-case/interactive) | WebRTC, WebSockets | Live auctions, betting, and shopping with sub-second video and synchronized data tracks on one session. |
| [IP camera dashboards](/concept/use-case/cameras) | Continuous WAN uploads | Keep RTSP on the LAN and pull only the cameras and renditions viewers actually open. |
| [Voice and video AI](/concept/use-case/ai) | WebRTC, WebSockets | Tunable reliability, faster-than-real-time bursts, on-demand inference, and media + prompts on one connection. |
