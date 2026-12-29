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

Pass a `Track.Consumer` to any consumer, which subscribes internally with its `subscription` option (the track's default when omitted). Call `update(subscription)` to change it and `info()` for the track's properties. A snapshot or window reader whose newest group is lost subscribes again to read the rest of it. Closing the consumer ends its subscription.

Pass a `schema` to a producer or consumer to validate each value. Producers take positional arguments `(value, at)`. Consumers yield `{ value, at }`. A window delivers the initial records in one nonempty `checkpoint` event. Live appends yield `push`. A catch-up header reports any `pop` and `skip` before batching unseen records in a checkpoint. Read `checkpoint.records[i]` at absolute index `checkpoint.index + i`. Enable `compression: "deflate"` on the underlying track for smaller payloads.

## Read snapshots

```ts
import { next, Snapshot } from "@moq/json";
import { Clock, Origin, Path, Time } from "@moq/net";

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
producer.update({ speed: 12 }, next(track, Time.Timestamp.fromInstant(Clock.now())));
producer.finish();

for await (const { value, at } of consumer) {
    console.log(at, value.speed);
}
consumer.close();
route.close();
origin.close();
```

Pass `delay` to `Snapshot.Consumer` if you align state updates with delayed media playout. A value that deltas grow past `maxSize` (default 32 MiB) costs its group, which is skipped; lower it when the publisher is untrusted. Rust twin: [`moq-json`](/lib/rs/moq-json).

## Publish with the current time

Use `Time.Timestamp.fromInstant(Clock.now())` to stamp snapshot and window writes with monotonic time. Pass the timestamp through `next(track, at)` to advance it when another write or refresh has already used the current tick. Pass explicit capture timestamps directly when you control their ordering.

```ts
import { Snapshot, Window, next } from "@moq/json";
import { Clock, Time, Track } from "@moq/net";

const track = new Track.Producer("current.json", { timescale: Time.Timescale.MILLI });
const state = new Snapshot.Producer({ track });
state.update({ speed: 42 }, next(track, Time.Timestamp.fromInstant(Clock.now())));

const history = new Track.Producer("history.json", { timescale: Time.Timescale.MILLI });
const window = new Window.Producer<number>({ track: history });
window.push(42, next(history, Time.Timestamp.fromInstant(Clock.now())));

// Finish each producer after the last write.
state.finish();
window.finish();
```
