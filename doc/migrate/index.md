---
title: Migration guides
description: Five-minute paths from incumbent live media stacks to MoQ
---

# Migration guides

These guides map common incumbent stacks onto MoQ in small, reversible steps.
Keep the existing clients while a gateway serves the same broadcast, then move
one publisher or player at a time.

| Starting point | Guide | First bridge |
| --- | --- | --- |
| LiveKit or WebRTC | [LiveKit and WebRTC](/migrate/livekit) | `moq import/export webrtc` |
| HLS or LL-HLS | [HLS and LL-HLS](/migrate/hls) | `moq export hls` |
| WebSockets or Socket.IO | [WebSockets](/migrate/websockets) | `@moq/json` tracks |
| RTMP, SRT, or RTSP | [Ingest](/migrate/ingest) | `moq import rtmp/srt/rtsp` |

The guides assume a relay is reachable and use the repository's current CLI and
library APIs. See [Production](/setup/prod) for operating a relay and
[Authentication](/guide/auth) for scoped tokens.
