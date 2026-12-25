---
title: "@moq/json"
description: JSON over MoQ tracks as snapshots, append streams, or sliding windows
---

# @moq/json

[![npm](https://img.shields.io/npm/v/@moq/json)](https://www.npmjs.com/package/@moq/json)
[![API](https://img.shields.io/badge/API-reference-blue)](/lib/js/api/json)

JSON over [`@moq/net`](/lib/js/net) tracks in three modes (see [hang data tracks](/concept/hang#data-tracks)):

- **Snapshot**: lossy latest value using RFC 7396 merge-patch deltas. `next()` yields each state in order (skipping superseded groups); `latest()` jumps to the newest. Set `refresh` on the track (e.g. `ratio: 8`) so late joiners get a fresh full snapshot.
- **Stream**: lossless ordered append log in one group (32 MiB retained tail).
- **Window**: bounded sliding window of records that late joiners can enter mid-stream (raw tracks only).

Enable `compression: "deflate"` on the underlying track for smaller payloads. Every write takes an explicit timestamp `(value, at)`, and consumers yield `{ value, at }`:

```ts
import { Snapshot } from "@moq/json";

// Schedule each state at its capture time.
const consumer = new Snapshot.Consumer<Telemetry>({ track });
for await (const { value, at } of consumer) {
    schedule(value, at);
}
```

Pass `delay` to `Snapshot.Consumer` if you align state updates with delayed media playout. Set `maxSize` when the publisher is untrusted: small deltas can otherwise grow the value without bound, and a group past it is skipped. Rust twin: [`moq-json`](/lib/rs/moq-json).
