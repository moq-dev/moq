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
import { next, Snapshot } from "@moq/json";
import { Origin, Path, Time } from "@moq/net";

type Telemetry = { speed: number };
const origin = new Origin.Producer();
const route = origin.route(Path.from("ride"), { hidden: true });
const track = route.broadcast.createTrack("speed", {
    timescale: Time.Timescale.MILLI,
    compression: "deflate",
});
if (!track) throw new Error("track name taken");

const producer = new Snapshot.Producer<Telemetry>({ track });
const consumer = new Snapshot.Consumer<Telemetry>({ track });
route.announce();
producer.update({ speed: 12 }, next(track, Time.Timestamp.now()));
producer.finish();

for await (const { value, at } of consumer) {
    console.log(at, value.speed);
}
consumer.close();
route.close();
origin.close();
```

Pass `delay` to `Snapshot.Consumer` if you align state updates with delayed media playout. A value that deltas grow past `maxSize` (default 32 MiB) costs its group, which is skipped; lower it when the publisher is untrusted. Rust twin: [`moq-json`](/lib/rs/moq-json).
