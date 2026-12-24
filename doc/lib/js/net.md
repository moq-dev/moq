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

const url = new URL("https://cdn.moq.dev/room");

// The origin is the routing table. The broadcast survives a reconnect.
const origin = new Moq.Origin.Producer();
const connection = await Moq.Connection.connect({
    url,
    // The first token rides SETUP (and `?jwt=` for older versions); others widen the grant.
    // A reloading `new Moq.Connection({ tokens })` also takes a Signal, set to replace them.
    tokens: [token],
    publish: origin.consume(),
    consume: origin,
});

// Hidden until its first track exists, then announced.
const route = origin.route(Moq.Path.from("chat.room"), { hidden: true });
const track = route.broadcast.createTrack("messages", { timescale: Moq.Time.Timescale.MILLI });
// Undefined while a live track already holds the name.
if (!track) throw new Error("track name taken");
const now = Moq.Time.Timestamp.now();
const group = track.appendGroup({ payload: new TextEncoder().encode("hello"), timestamp: now });
group.finishAt(group.start); // the last group; otherwise pass the next one's start
route.announce();
```

## Key behaviors

- **Origins outlive sessions**: `new Moq.Connection({ url })` pools connections by URL and reconnects automatically (including following `GOAWAY`). Publish routes on an `Origin.Producer` so broadcasts survive reconnects. On a `GOAWAY`, or once WebTransport replaces the WebSocket fallback, the old session keeps serving until it is idle and the new one has delivered its announcements, up to `goaway.handover`. One that announced a broadcast lasts that whole window. Use `{ hidden: true }` while setting up tracks, then call `route.announce()`.
- **Follow vs request**: use `origin.follow(path)` for players that should seamlessly switch to restarted publishers, or `origin.request(path)` to stay pinned to one stream identity. Use `origin.announced(prefix)` to list live broadcasts and `origin.claim(prefix)` to serve paths on demand. See [Identity and recovery](/concept/identity).
- **Serve tracks on demand**: open `using requests = broadcast.requests()` before sharing the broadcast, then accept or reject each `await requests.requestedTrack()`. After `broadcast.serveMeta()`, a name served this way also gets separate metadata requests (`request.meta`), while a track from `createTrack` shares its payload copy with metadata readers.
- **Ending a group**: call `finishAt(end)` as soon as the end is known: `start + 1n` untimed, or the next group's start when timestamps follow a fixed cadence. Otherwise hold the group until the next append and pass that group's start. The last group ends at its last frame's timestamp; closing an earlier one there makes later time seeks pass it by.
- **Demand**: `broadcast.demand().wanted` is a signal that is true while anyone reads any track, so an on-demand publisher can idle. `broadcast.demandWhere((name) => !name.startsWith(".status"))` counts only the tracks it names.
- **Ending cleanly**: call `track.finish()` then `track.close()` when content ends; close the broadcast/route once late readers no longer need it.
- **Timing & durations**: tracks are timed (`timescale`) or untimed (omitted); pass explicit `Time.Timestamp` values on every frame write. All durations (`maxAge`, timeouts, join ranges) use [`@moq/clock`](./clock) (`Moq.Clock.Duration`).
- **Subscriptions & `maxAge`**: `track.subscribe()` defaults to live edge only (`max: 0`). Authored tracks default to `maxAge: 0`; set a larger duration (or `null` for unlimited) if late joiners or fetches need history. Pass `{ ranges: [...] }` for time seeks, history, or live joins.
- **Group errors are gaps**: an error from a group's `readFrame()` ends only that group; continue reading the next group. Never match on error codes.
- **In-band auth (`moq-lite-07`)**: `connection.auth` is a signal holding the auth handle, `undefined` while disabled. Inspect `connection.auth.peek()?.grant`, and call `connection.auth.peek()?.add(token)` or update the `tokens` signal to renew credentials without reconnecting, and track status via `connection.watch(token)` / `connection.answered()`.
- **Publish grants**: an uncovered local broadcast is withheld and logged until a grant covers it. The connection stays up, requests for it are refused, and pending token answers settle before the check.
- **Bandwidth & multi-CDN**: use `connection.allocator` to share uplink estimates across publishers, `connection.viewers` to share downlink estimates across players, and `origin.withPriority(rank)` + `{ cost }` to rank multiple relay/CDN connections ([Multiple CDNs](/concept/moq-lite#multiple-cdns)).
- **Streaming large frames**: write and read arbitrarily large frames incrementally without buffering the whole frame in memory:

```ts
const frame = group.createFrame({ size: file.size, timestamp: Moq.Time.Timestamp.now() });
for await (const chunk of file.stream()) frame.write(chunk);
frame.finish();

const reader = await consumer.nextFrame();
for (let chunk = await reader?.readChunk(); chunk; chunk = await reader?.readChunk()) save(chunk);
```

Examples: [`js/net/examples/`](https://github.com/moq-dev/moq/tree/main/js/net/examples). Runs in browsers and [server-side](/lib/js/#server-side).
