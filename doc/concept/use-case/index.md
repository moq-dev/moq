---
title: Use Cases
description: Where MoQ fits, compared with what it replaces
---

# Use Cases

The same relay can carry a studio feed, a video call, and bids at a live
auction. Each viewer chooses which tracks to receive and how much to buffer.

[Compare MoQ, WebRTC, and LL-HLS](/concept/use-case/compare) by latency,
delivery cost, device support, and DRM.

| Use case | Replaces | Why MoQ fits |
| --- | --- | --- |
| [Distribution](/concept/use-case/distribution) | HLS, DASH | Relays share upstream traffic while each viewer chooses a buffer. |
| [Contribution](/concept/use-case/contribution) | RTMP, SRT | Pull-based delivery, optional on-demand encoding, and identity-based failover. |
| [IP camera dashboards](/concept/use-case/cameras) | Continuous WAN uploads | Keep RTSP on the LAN and send only the tracks viewers request. |
| [Conferencing](/concept/use-case/conferencing) | WebRTC | Bidirectional on one session, browser control of the pipeline, no SDP or TURN. |
| [Interactive live video](/concept/use-case/interactive) | WebRTC, WebSockets | Live auctions, betting, and shopping with bids and video on one session. |
| [AI](/concept/use-case/ai) | WebRTC, WebSockets | Adjustable reliability, on-demand inference, media and prompts on one connection. |
