<p align="center">
	<img height="128px" src="https://raw.githubusercontent.com/moq-dev/moq/main/.github/logo.svg" alt="Media over QUIC">
</p>

# @moq/json

[![npm version](https://img.shields.io/npm/v/@moq/json)](https://www.npmjs.com/package/@moq/json)
[![TypeScript](https://img.shields.io/badge/TypeScript-ready-blue.svg)](https://www.typescriptlang.org/)

JSON publishing over [Media over QUIC](https://moq.dev/) tracks, in three modes:

- **`Snapshot`**: lossy. One JSON value updated over time; a newer group supersedes the older ones, and a consumer reads every state it receives or skips to the most recent.
- **`Stream`**: lossless. An ordered append-log of self-contained records; every record is preserved and delivered in order, nothing is ever superseded.
- **`Window`**: bounded. A sliding sequence of records that can be joined in the middle and reports checkpoints, pushes, pops, and skips.

Pick `Snapshot` when consumers care about "what is the value now" (a catalog, a status document), `Stream` when they care about every record (an event log, a media timeline), and `Window` when only a bounded recent sequence matters.

## Quick Start

```bash
bun add @moq/json
```

### Snapshot: the latest value

A JSON value is published over a [`@moq/net`](https://www.npmjs.com/package/@moq/net) track as a series of groups. Each group is self-contained: its first frame is a full snapshot and any following frames are [RFC 7396 JSON Merge Patch](https://www.rfc-editor.org/rfc/rfc7396.html) deltas applied in order. A late joiner never needs older groups: it jumps to the newest one, reads the snapshot, and applies the deltas. This is lossy by design: superseded groups are dropped.

```ts
import { Snapshot, next } from "@moq/json";
import { Clock, Time } from "@moq/net";

// Publish: each update supersedes the last.
const producer = new Snapshot.Producer({ track });
producer.update({ hello: "world" }, next(track, Time.Timestamp.fromInstant(Clock.now())));

// Consume: each state in order, with the timestamp of the frame that produced it. The consumer
// subscribes to the track itself; pass `broadcast.track(name)` for a remote one.
const consumer = new Snapshot.Consumer({ track });
for await (const { value, at } of consumer) {
	console.log(value, at);
}

// Or skip to the newest state, collapsing any backlog.
const current = await consumer.latest();
```

Changes ride as merge-patch deltas by default; pass `{ deltas: false }` to make every change a fresh single-frame snapshot group. A group of deltas runs until a joiner wants a fresh one: give the track a `refresh` ratio (`broadcast.createTrack(name, { refresh: { ratio: 8 } })`), and once the deltas outweigh that many snapshots a join asks for a new group, which the producer answers by restating the value one tick after the last timed edit or at the latest scale-less key. Without a ratio a group rolls only at its frame or byte cap. Arrays are replaced wholesale within a delta; a value set to `null` falls back to a snapshot, since merge patch reads `null` as a key deletion.

For clock-stamped snapshot and window writes, `next(track, at)` moves the clock past the newest group's start and the last edit when necessary. Explicit capture times stay as supplied. A delta must reach the last frame's tick and a new snapshot must pass it. A timed refresh occupies the tick after the last edit. Choose a timescale fine enough to separate writes that may open groups.

### Stream: every record

An ordered log of self-contained records, one JSON value per frame, all riding a single group. Nothing is superseded: a consumer yields every record in order.

```ts
import { Stream } from "@moq/json";
import { Clock, Time } from "@moq/net";

const producer = new Stream.Producer({ track });
producer.append({ event: "started" }, Time.Timestamp.fromInstant(Clock.now()));
producer.append({ event: "stopped" }, Time.Timestamp.fromInstant(Clock.now()));

const consumer = new Stream.Consumer({ track });
for await (const { value, at } of consumer) {
	console.log(value, at);
}
```

### Window: recent records

Push records at the back and retire them from the front. A reader gets the first header's records in one `checkpoint`, even when it subscribed before the first write. After that, single appends arrive as `push` events. A header that adds multiple records or also reports a `pop` or `skip` delivers its unseen records together. Read `checkpoint.records.at(-1)` for the newest one. The batch shares the header's timestamp (`at`).

```ts
import { Window, next } from "@moq/json";
import { Clock, Time } from "@moq/net";

const producer = new Window.Producer<number>({ track });
const consumer = new Window.Consumer<number>({ track });
producer.push(42, next(track, Time.Timestamp.fromInstant(Clock.now())));
console.log(await consumer.next());
consumer.close();
producer.finish();
```

## Tracks and timestamps

Every consumer takes a `Track.Consumer` and subscribes internally, asking for its `subscription` option (the track's default when omitted). Retune it with `update(subscription)`, and read the track's properties with `info()`. A snapshot or window reader whose newest group is lost subscribes again to read the rest of it. Producers take positional `(value, at)`, where `at` is the capture time written as the frame timestamp. Nothing fills in now: a timed track needs `at` on every write, and an untimed track takes an unscaled timestamp.

Compression is the track's: create it with `compression: "deflate"` (`broadcast.createTrack(name, { compression: "deflate" })`) and `@moq/net` compresses each group on the wire, while every reader sees plain JSON. JSON is small and repetitive, so set it on JSON tracks. `Config` is the codec options; `Producer.Config` / `Consumer.Config` add the track.
