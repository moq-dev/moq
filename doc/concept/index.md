---
title: Concepts
description: How the MoQ stack fits together
---

# Concepts

MoQ is a stack of small, independent layers. Relays only implement the middle layer (`moq-lite`), which is why they can cache and fan out media or arbitrary data without parsing payloads.

| Layer | Role | Implemented by |
| --- | --- | --- |
| **Application** | Your product: rooms, auth, AI, telemetry, custom tracks. | You |
| **[hang](/concept/hang)** | Media catalog, codec configs, timestamped frames, data tracks. | `hang`, `@moq/hang` |
| **[moq-lite](/concept/moq-lite)** | Generic live pub/sub: broadcasts, tracks, groups, frames, datagrams. | `moq-net`, `@moq/net`, relays, CDNs |
| **[Transport](/concept/transport)** | QUIC streams (WebTransport in browsers, automatic WebSocket fallback). | Browsers, `moq-tokio` |

## The mental model

A **broadcast** is a named, discoverable collection of **tracks** from one publisher. A **track** is a live sequence of **groups**, and each group is an ordered sequence of **frames** sent on its own QUIC stream. Groups are independent: they can be prioritized against each other and skipped under congestion without corrupting later groups (for video, one group = one GoP starting at a keyframe). Tracks can also send unreliable [datagrams](/concept/moq-lite#datagrams) when loss is preferable to delay.

Subscribers pull. Nothing leaves a publisher until someone subscribes, relays merge duplicate subscriptions upstream, and every viewer chooses its own latency budget, so one broadcast can serve a 100 ms interactive call and a 10 s buffered stream at the same time.

## Guides

- **[Transport](/concept/transport)**: why QUIC, WebTransport, WebSocket fallback, raw QUIC, and local sockets.
- **[moq-lite](/concept/moq-lite)**: broadcasts, discovery, grants, subscriptions, priorities, refresh, and datagrams.
- **[Addressing by time](/concept/time-addressing)**: seeking, fetching single groups, and publishing clean timelines.
- **[Identity and recovery](/concept/identity)**: stream identities, restarts vs failover, and on-demand workers.
- **[Routing and federation](/concept/routing)**: relay path ranking, upstream links, and local-to-CDN federation.
- **[hang](/concept/hang)**: media catalog, containers, captions, thumbnails, data tracks, and E2EE.
- **[Archives](/concept/archives)**: recording broadcasts to object storage and serving them back.
- **[Audio jitter](/concept/audio-jitter)**: automatic latency sizing and stall recovery.
- **[Compressed tracks](/concept/compression)**: per-group DEFLATE compression for repetitive data.
- **[Stats](/concept/stats)**: media quality reports, health grading, and relay traffic telemetry.
- **[Standards](/concept/standard)**: IETF `moq-transport`, MSF, and LOC interoperability.
- **[Use cases](/concept/use-case/)**: [MoQ vs WebRTC vs LL-HLS](/concept/use-case/compare), contribution, distribution, conferencing, IP cameras, interactive video, and AI.
