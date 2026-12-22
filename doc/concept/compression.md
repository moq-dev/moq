---
title: Compressed tracks
description: Per-group DEFLATE compression for repetitive data tracks
---

# Compressed tracks

A publisher can enable per-group DEFLATE compression ([moq-flate](/draft/moq-flate)) on a track. Frames compress against earlier frames in the same group, starting a fresh dictionary on the next group. Applications still write and read plain frames; relays forward compressed bytes to `moq-lite-07` peers and inflate once per group for older peers.

```rust
let info = moq_net::track::Info::default().with_compression(moq_net::track::Compression::Deflate);
```

```ts
const track = broadcast.createTrack("state.json", { compression: "deflate" });
```

## When to use it

- **Turn it on** for repetitive text or structured data: JSON state, catalogs, captions, logs. `catalog.json` and relay [stats](/concept/stats) tracks enable it automatically.
- **Leave it off** for encoded audio/video or encrypted payloads: DEFLATE will not shrink them and only wastes CPU. Datagram tracks cannot be compressed.

## Relay behavior

Relays never compress; they store and forward compressed groups as-is. If a subscriber connects on an older protocol version that lacks compression, the relay inflates the group once and shares that cached copy across all plain readers (bounded by the 32 MiB frame limit to prevent decompression bombs).
