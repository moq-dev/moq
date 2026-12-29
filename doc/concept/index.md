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
| **[Transport](/concept/transport)** | QUIC streams (WebTransport in browsers, automatic WebSocket fallback). | Browsers, `moq-tokio`, `moq-uring` |

## The mental model

A **broadcast** is a named, discoverable collection of **tracks** from one publisher. A **track** is a live sequence of **groups**, and each group is an ordered sequence of **frames** sent on its own QUIC stream. Groups are independent: they can be prioritized against each other and skipped under congestion without corrupting later groups (for video, one group = one GoP starting at a keyframe). Tracks can also send unreliable [datagrams](/concept/moq-lite#datagrams) when loss is preferable to delay.

Subscribers pull. Nothing leaves a publisher until someone subscribes, relays merge duplicate subscriptions upstream, and every viewer chooses its own latency budget, so one broadcast can serve a 100 ms interactive call and a 10 s buffered stream at the same time.

## Guides

- **[Benchmarks](/benchmarks)**: measured latency, relay sizing, congestion control, and download sizes.
- **[Transport](/concept/transport)**: QUIC, WebTransport, WebSocket fallback, congestion control, and local stream transports.
- **[moq-lite](/concept/moq-lite)**: broadcasts, discovery, grants, subscriptions, priorities, refresh, and datagrams.
- **[hang](/concept/hang)**: media catalog, containers, captions, thumbnails, and data tracks.
- **[Use cases](/concept/use-case/)**: [MoQ vs WebRTC vs LL-HLS](/concept/use-case/compare), contribution, distribution, conferencing, IP cameras, interactive video, and AI.
- **Deep dives**: [Addressing by time](/concept/time-addressing), [Identity and recovery](/concept/identity), [Routing and federation](/concept/routing), [Archives](/concept/archives), [Audio jitter](/concept/audio-jitter), [Compressed tracks](/concept/compression), [Stats](/concept/stats), and [Standards](/concept/standard).
