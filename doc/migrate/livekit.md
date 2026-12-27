---
title: From LiveKit and WebRTC to MoQ
description: Move rooms, access tokens, browser media, and agents from LiveKit to MoQ
---

# From LiveKit and WebRTC to MoQ

Keep the LiveKit deployment for existing participants while a MoQ broadcast
serves the next client. A room is a path prefix, so the relay does not need a
separate SFU process for every room. The [other migration guides](/migrate/)
cover distribution, data channels, and legacy ingest.

## Map the pieces

| LiveKit or WebRTC | MoQ | Migration note |
| --- | --- | --- |
| LiveKit room and participants | `@moq/room` and a relay path | `Local` publishes camera and screen broadcasts, and `Room` follows participants. |
| `AccessToken` | `@moq/auth` `Key.sign` with `claims(room, identity)` | Publish access is scoped to the participant path. |
| `livekit-client` tracks | `@moq/publish` and `@moq/watch` | The browser keeps WebCodecs frames and chooses its own buffer. |
| DataChannel messages | `@moq/json` `Snapshot`, `Stream`, or `Window` | Pick latest state, a lossless log, or a bounded history. |
| Python LiveKit Agents | Python `moq-rs` | Subscribe to media and publish agent audio or JSON tracks from the same room prefix. |

## Replace the room join

The incumbent join usually hands a token to `room.connect`:

```ts
type LiveKitRoom = { connect(url: string, token: string): Promise<void> };
declare const room: LiveKitRoom;
declare const livekitToken: string;
await room.connect("wss://rtc.example.com", livekitToken);
```

The token service signs the room and participant identity, then the browser
uses the short-lived token to enable its local publisher. Keep the same user
and room records you already use for LiveKit. Never put the signing key in the
browser bundle.

The server-side token step is small:

```ts
import { claims } from "@moq/room";
import { Key } from "@moq/auth";

declare const key: Key;
const token = await Key.sign(key, {
	...claims("meet/demo", "alice"),
	expires: Math.floor(Date.now() / 1000) + 3600,
});
```

```ts
import { Local, Room } from "@moq/room";
import { Connection, Path } from "@moq/net";

declare const token: string;
const connection = new Connection({
	url: new URL("https://relay.example.com/meet/demo"),
	tokens: [token],
	enabled: true,
});
const identity = Path.from("alice");
const local = new Local({
	origin: connection.origin,
	bandwidth: connection.allocator,
	identity,
	user: { name: "Alice" },
});
local.enabled.set(true);
local.camera.enabled.set(true);
local.microphone.enabled.set(true);

const room = new Room({
	origin: connection.origin,
	viewers: connection.viewers,
	identity,
});
```

The room roster is announcement-driven. There is no SDP renegotiation when a
participant joins. Attach a remote member's canvas and set its `muted` signal
when the UI needs to silence it.

For an agent that emits audio faster than real time, set
`<moq-watch lookahead="30s">` so the player paces the burst. Call `reset()` on
the element when a barge-in replaces the pending response. Keep `lookahead` at
zero for ordinary live conversation.

## Move agent audio and state

An agent can publish a normal media broadcast and a JSON track under its own
identity. Use a `Snapshot` for the current transcript or tool state, a
`Stream` when every event matters, and a `Window` when late joiners need only a
bounded tail. Python `moq-rs` exposes the same Rust core, so the agent can keep
its existing model and audio pipeline.

For example, an agent can publish a timed status snapshot alongside its audio.
The URL is the room root, so the route is relative to `meet/demo`. Keep the
client open for the agent's lifetime:

```python
import asyncio
import moq

async def publish_status(url: str, token: str) -> None:
    async with moq.Client(url, tokens=[token]) as client:
        route = client.route("agent", hidden=True)
        track = route.broadcast.publish_track("status", moq.TrackInfo(timescale=1_000))
        route.announce()
        status = moq.json.SnapshotProducer(route.broadcast, track)
        status.update({"state": "ready"}, moq.Timestamp(0, 1_000))
        await asyncio.Event().wait()  # replace with the agent's shutdown event
```

The Rust JSON twin uses the same snapshot semantics when an agent runs outside
the browser:

```rust
use moq_json::snapshot::{Config, Producer};

let mut transcript = Producer::new(track, Config::default());
transcript.update(&"ready".to_owned(), moq_net::Timestamp::from_secs(0)?)?;
```

## Keep WebRTC clients during the cutover

Run the WebRTC gateway beside the relay and point it at the same broadcast.
`import webrtc --listen` accepts WHIP publishers, while `export webrtc
--listen` serves WHEP players. The room convention puts a camera at
`{identity}/camera.hang`, so bridge that path and pass the same scoped token to
the gateway. Use a separate `{identity}/screen.hang` bridge if screen sharing
also needs WebRTC compatibility. These listeners serve WHIP/WHEP clients. A
`livekit-client` participant remains inside the LiveKit SFU, so use LiveKit's
own ingress or egress when those rooms must exchange media with MoQ.

```bash
moq --connect https://relay.example.com/meet/demo --connect-token "$TOKEN" --broadcast alice/camera.hang \
    import webrtc --listen '[::]:8080'
moq --connect https://relay.example.com/meet/demo --connect-token "$TOKEN" --broadcast alice/camera.hang \
    export webrtc --listen '[::]:8081'
```

Put TLS and authorization in front of the HTTP listeners. Move publishers and
players to the relay one at a time, then remove the gateway after the last
WebRTC client leaves. Each WHIP ingest gets a fresh publisher identity, so a
reconnect is a clean restart rather than a reused stream identity.

## Browser and audio caveats

- Safari and iOS use the MoQ WebSocket fallback when WebTransport is not
  usable. A lost TCP packet can hold every track on that session.
- A React, Vue, or Svelte wrapper must release every component-owned handle on
  permanent unmount. Call `room.close()`, `local.close()`, and
  `connection.close()`. Removing a `<moq-watch>` pauses it, while its permanent
  `close()` releases subscriptions. Follow the [framework integration cleanup
  pattern](/lib/js/frameworks) so React StrictMode does not close a still-
  connected element during its development-only effect replay.
- `Local` requests `echoCancellation: { ideal: true }` for its microphone. Custom
  browser capture and native audio pipelines still need to request or provide
  their own AEC.
- Browser autoplay still requires a user gesture for audible playback.

The component-owned cleanup is explicit:

```ts
import { Connection } from "@moq/net";
import { Local, Room } from "@moq/room";

function dispose(room: Room, local: Local, connection: Connection): void {
	room.close();
	local.close();
	connection.close();
}
```
