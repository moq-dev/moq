---
title: "@moq/net"
description: Core MoQ pub/sub layer in TypeScript
---

# @moq/net

[![npm](https://img.shields.io/npm/v/@moq/net)](https://www.npmjs.com/package/@moq/net)
[![API](https://img.shields.io/badge/API-reference-blue)](/lib/js/api/net)

The TypeScript twin of [`moq-net`](/lib/rs/moq-net): connections, origins, broadcasts, tracks, groups, frames, and discovery over `moq-lite` and `moq-transport`. See [moq-lite](/concept/moq-lite) for the protocol model and [API reference](/lib/js/api/net) for full signatures.

```ts
import * as Moq from "@moq/net";

const url = new URL("https://cdn.moq.dev/anon");

// The origin is the routing table. The broadcast survives a reconnect.
const origin = new Moq.Origin.Producer();
const session = await Moq.Connection.connect({
    url,
    // For a protected path, also pass tokens: [yourToken].
    publish: origin.consume(),
    consume: origin,
});

// Hidden until its first track exists, then announced.
const route = origin.route(Moq.Path.from("chat.room"), { hidden: true });
const track = route.broadcast.createTrack("messages", { timescale: Moq.Time.Timescale.MILLI });
// Undefined while a live track already holds the name.
if (!track) throw new Error("track name taken");
const now = Moq.Time.Timestamp.fromInstant(Moq.Clock.now());
const group = track.appendGroup({ payload: new TextEncoder().encode("hello"), timestamp: now });
group.finishAt(group.start + 1n); // one-tick final group; otherwise pass the next one's start
track.finish();
route.announce();
```

## Connection options

By default, WebTransport gets a head start and WebSocket provides a fallback. Pass an options object to tune either transport, or `false` to disable one of them.

```ts
// WebTransport only, with a SHA-256 certificate pin.
const pinned = await Moq.Connection.connect({
    url,
    websocket: false,
    webtransport: { serverCertificateHashes: [{ value: fingerprint }] },
});

// WebSocket only, with automatic reconnects.
const connection = new Moq.Connection({ url, webtransport: false });
```

If you already have a connected transport, pass `{ url, transport }` to `Moq.Connection.connect` and omit `versions`, `webtransport`, `websocket`, and `urlAuth`.
For a binary credential in SETUP, pass `setupToken` and omit `tokens` and `urlAuth`.

`new Moq.Connection` shares by URL and ordered versions when possible. Use `share: true` with only `url`, `versions`, and `enabled`.
For custom origins, transport settings, credentials, or reconnect policies, omit `share` or set `share: false`.
TypeScript checks these combinations. In JavaScript, invalid combinations throw a `TypeError` at construction or reject the one-shot connect promise.

## Key behaviors

- **Origins outlive sessions**: `new Moq.Connection({ url })` pools connections by URL and reconnects automatically (including following `GOAWAY`). Publish routes on an `Origin.Producer` so broadcasts survive reconnects. On a `GOAWAY`, or once WebTransport replaces the WebSocket fallback, the old session keeps serving until it is idle and the new one has delivered its announcements, up to `goaway.handover` after the new one connects. One that announced a broadcast lasts that whole window. Use `{ hidden: true }` while setting up tracks, then call `route.announce()`.
- **Follow vs request**: use `origin.follow(path)` for players that should seamlessly switch to restarted publishers, or `origin.request(path)` to stay pinned to one stream identity. Use `origin.announced(prefix)` to list live broadcasts and `origin.claim(prefix)` to serve paths on demand. See [Identity and recovery](/concept/identity).
- **Serve tracks on demand**: open `using requests = broadcast.requests()` before sharing the broadcast, then accept or reject each `await requests.requestedTrack()`. After `broadcast.serveMeta()`, a name served this way also gets separate metadata requests (`request.meta`), while a track from `createTrack` shares its payload copy with metadata readers.
- **Ending a group**: call `finishAt(end)` as soon as the end is known: `start + 1n` for an untimed track, or the next group's start when timestamps follow a fixed cadence. For the final timed group, use its presentation end. The last frame's timestamp is an accepted fallback, although a time seek can skip content at that exact timestamp. Otherwise hold the group until the next append and pass that group's start.
- **Demand**: `broadcast.demand().wanted` is a signal that is true while anyone reads any track, so an on-demand publisher can idle. `broadcast.demandWhere((name) => !name.startsWith(".status"))` counts only the tracks it names.
- **Ending cleanly**: call `track.finish()` when content ends. Keep the track and route open until late readers no longer need them, then close both.
- **Timing & durations**. Pass a timestamp on every frame. On a timed track, choose one origin for all frames. Use `Moq.Time.Timestamp.fromInstant(Moq.Clock.now())` for monotonic time since `Instant.ZERO`, `fromDuration(elapsed)` for a custom origin, or `fromWall(Moq.Clock.wall())` for Unix time. On an untimed track, omit `timescale` and use `Moq.Time.Timestamp.unscaled(key)`. Durations such as `maxAge` use [`@moq/clock`](./clock) (`Moq.Clock.Duration`).
- **Subscriptions & `maxAge`**: `track.subscribe()` defaults to live edge only (`max: 0`). Authored tracks default to `maxAge: 0`; set a larger duration (or `null` for unlimited) if late joiners or fetches need history. Pass `{ ranges: [...] }` for time seeks, history, or live joins.
- **Latest value**: read a status, snapshot, or renewed token with `broadcast.track(name).subscribe().ordered()` and `readFrame()`. It reads frames across groups and moves on from a group that was superseded, evicted, or aborted, so only the track's own error ends it.
- **Group errors are gaps**: an error from a group's `readFrame()` ends only that group; continue reading the next group. Never match on error codes.
- **Request failures**: `Moq.Errors.retry(err)` reports whether a failed track request should be retried or rerouted. For a reconnecting `Connection`, inspect its `error` and `failure` signals instead.
- **Prefix helpers (`@moq/net/prefix`)**: subpath export with `Prefix`, `Prefixes`, `InvalidPrefix`, `parts`, `escape`, and `unescape` for path-prefix validation and matching.
- **In-band auth** lets you inspect `connection.auth.peek()?.grant` and renew credentials by updating the `tokens` signal. To require it, pass `versions: Moq.Versions.supporting({ auth: true })` to `new Moq.Connection`. The filter keeps the default preference order. A connection rejects an empty list.
- **URL credentials**: a caller-configured URL carrying `?jwt=` cannot be combined with non-empty `tokens` or `Dials`, including an empty `?jwt=`. A peer-supplied `GOAWAY` redirect may carry its own `?jwt=` alongside configured credentials.
- **Publish grants**: an uncovered local broadcast is withheld and logged until a grant covers it. The connection stays up, requests for it are refused, and pending token answers settle before the check.
- **Bandwidth & multi-CDN**: use `connection.allocator` to share uplink estimates across publishers, `connection.viewers` to share downlink estimates across players, and `origin.withPriority(rank)` + `{ cost }` to rank multiple relay/CDN connections ([Multiple CDNs](/concept/moq-lite#multiple-cdns)).
- **Streaming large frames**: write and read arbitrarily large frames incrementally without buffering the whole frame in memory:

```ts
const frame = group.createFrame({ size: file.size, timestamp: Moq.Time.Timestamp.fromInstant(Moq.Clock.now()) });
for await (const chunk of file.stream()) frame.write(chunk);
frame.finish();

const reader = await consumer.nextFrame();
for (let chunk = await reader?.readChunk(); chunk; chunk = await reader?.readChunk()) save(chunk);
```

Examples: [`js/net/examples/`](https://github.com/moq-dev/moq/tree/main/js/net/examples). Runs in browsers and [server-side](/lib/js/#server-side).
