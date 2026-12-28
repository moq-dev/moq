---
title: From WebSockets and Socket.IO to MoQ
description: Replace custom WebSocket fan-out and Redis state with MoQ tracks
---

# From WebSockets and Socket.IO to MoQ

Use MoQ when a custom WebSocket service has grown a pub/sub layer, a late
joiner snapshot, and separate rules for lossy updates. A relay handles the
fan-out, while tracks make retention and delivery semantics explicit. The
[migration index](/migrate/) has media-oriented guides too.

## Map the pieces

| WebSocket stack | MoQ | Migration note |
| --- | --- | --- |
| `ws` or Socket.IO sessions | `@moq/net` over WebTransport | `@moq/net` negotiates the `@moq/qmux` WebSocket fallback when QUIC is unavailable. |
| Redis pub/sub fan-out | `moq-relay` | Matching subscriptions share an upstream fetch and the relay caches held groups. |
| Current room or dashboard state | `@moq/json` `Snapshot` | RFC 7396 merge patches update one value, and `latest()` sheds stale states for a late joiner. |
| Ordered audit or command log | `@moq/json` `Stream` | Every record is delivered in order. |
| Bounded activity feed | `@moq/json` `Window` | The publisher trims the front and tells a reader what it skipped. |
| Ephemeral cursor or presence hint | MoQ datagram | Datagrams are lossy and have no replay. Keep authoritative state in a track. |

## Move state before moving transport

The old service often sends a full JSON document to each new socket and then
publishes patches through Redis. A snapshot track makes that contract explicit.

The incumbent side is usually an event name plus a full state payload:

```text
socket.emit("state", currentState)
redis.publish("room:demo", JSON.stringify(patch))
socket.on("state", render)
```

The MoQ publisher owns a timed track and a route. `next()` advances a timestamp
when a second update lands in the same millisecond, so each new group has a
valid start.

```ts
import { Snapshot, next } from "@moq/json";
import * as Moq from "@moq/net";

const origin = new Moq.Origin.Producer();
const connection = new Moq.Connection({
	url: new URL("https://relay.example.com/room/demo"),
	enabled: true,
	publish: origin.consume(),
	consume: origin,
});
const route = origin.route(Moq.Path.from("state"));
const track = route.broadcast.createTrack("state", { timescale: Moq.Time.Timescale.MILLI });
if (!track) throw new Error("state track already exists");
const state = new Snapshot.Producer({ track });
state.update({ online: true, room: "demo" }, next(track, Moq.Time.Timestamp.fromInstant(Moq.Clock.now())));
route.announce();
```

A reader can join later and ask only for the current state:

```ts
import { Snapshot } from "@moq/json";
import * as Moq from "@moq/net";

const origin = new Moq.Origin.Producer();
const connection = await Moq.Connection.connect({
	url: new URL("https://relay.example.com/room/demo"),
	consume: origin,
});
const request = origin.request(Moq.Path.from("state"));
const broadcast = await request.broadcast();
const track = broadcast.track("state");
const state = new Snapshot.Consumer({ track });
const current = await state.latest();
if (current) console.log(current.value);
state.close();
request.close();
await connection.close();
origin.close();
```

Readers that only need the current value call `latest()`, which skips
superseded groups instead of replaying an unbounded backlog. Use `Stream` for
commands or audit records where dropping an event would be incorrect. `Stream`
retains a 32 MiB tail, so use `Window` or an archive for larger logs. Use a
`Window` when a reader can start at the oldest retained event and accept an
explicit skip.

## Move clients and keep a fallback

Publish the state track on the same connection as media or other application
tracks. The browser can keep a single `@moq/net` connection, and QMux carries
the same stream and datagram model over a WebSocket when UDP is blocked. This
keeps one application protocol while the network path changes.

The relay can stay a separate `moq-relay` process, or an application can embed
`moq_relay::Relay` and mount its own routes around the assembled relay.

Do not use datagrams for a presence record that must survive reconnects. Send a
new snapshot when a participant's authoritative state changes, and use a
datagram only for a hint such as a pointer position that is safe to lose.

## Rust counterpart

`window::Producer` owns the track and writes each JSON value with its explicit
timestamp. Create the track with a timescale so readers can preserve capture
time.

```rust
use moq_json::window::{Config, Producer};

let mut window = Producer::new(track, Config::default());
window.push(&"connected".to_owned(), moq_net::Timestamp::from_secs(0)?)?;
```

For a small migration, run the old WebSocket service and publish its state to
the new track in parallel. Switch consumers after they have observed one
complete snapshot, then retire the Redis fan-out once no old socket remains.
