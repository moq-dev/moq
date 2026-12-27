<p align="center">
	<img height="128px" src="https://raw.githubusercontent.com/moq-dev/moq/main/.github/logo.svg" alt="Media over QUIC">
</p>

# @moq/room

[![npm version](https://img.shields.io/npm/v/@moq/room)](https://www.npmjs.com/package/@moq/room)
[![TypeScript](https://img.shields.io/badge/TypeScript-ready-blue.svg)](https://www.typescriptlang.org/)

Headless multi-participant rooms over [Media over QUIC](https://moq.dev/). A room is a path prefix. There is no service and no storage: joining is minting a moq-auth token rooted at that prefix (the LiveKit AccessToken analogue) and dialing the relay.

Participants are discovered from the announce stream. Identity is the path before `camera.hang` / `screen.hang`. Each participant publishes:

- `{identity}/camera.hang`: camera + microphone, hd/sd renditions
- `{identity}/screen.hang`: screenshare; its announce/unannounce is the share lifecycle

This is the generic room layer extracted from [hang.live](https://hang.live) (roster, local/remote, `hang/*.json` metadata) and [iroh-live](https://github.com/n0-computer/iroh-live) (the `chat` track `iroh-rooms` is moving onto the announce bus). Memes, 3D layout, chat UI, and accounts stay in the app.

## Install

```bash
bun add @moq/room
```

## Token

On your application server, sign `claims("meet/demo", "alice")` from `@moq/room` with [`@moq/auth`](https://www.npmjs.com/package/@moq/auth). The room is the token root. Alice can subscribe to everyone and publish only under her identity. Return the signed token to the browser and keep the signing key on the server.

On a public prefix (`anon/`), skip the token and dial that path directly.

## Usage

```ts
import { Local, Room } from "@moq/room";
import { Connection, Path } from "@moq/net";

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

const room = new Room({ origin: connection.origin, viewers: connection.viewers, identity });

// room.out.remotes is a ReadonlyMap<identity, Remote>. Each Remote has out.camera and
// out.screen Members; call member.canvas.set(canvas) to display video and
// member.muted.set(true) to silence them. member.player is the Watch.Player, reporting
// the playing timestamps and receive stats.
```

Both broadcasts default to `onDemand: "retain"`. Video encodes while published, so late viewers can fetch recent frames. Audio retains raw samples until someone listens. Set `onDemand` to `"off"` to encode both continuously or `"all"` to encode video only when watched. These modes leave capture open. Override either broadcast with `camera.onDemand` or `screen.onDemand`.

For example, pass `screen: { onDemand: "all", video: { renditions: { slides: { frameRate: 15 } } } }` to `Local` for a single on-demand video track. The map replaces `video/hd` (1080p) and `video/sd` (540p). The picker requests at most 1920×1080 and prefers 30 fps unless you provide `screen.video.constraints`. See the [three-rendition example](https://moq.dev/lib/js/room#screen-sharing-and-on-demand-encoding).

A browser can fail to encode video while the device itself stays live. `local.camera.error` and `local.screen.error` report the failure, and their `retry()` restarts the failed renditions without reopening the device. `local.microphone` and `local.screen.audio` have the same `error` and `retry()` for audio, plus `blocked`, which is true while the browser holds audio capture until the page's first click or keypress.

If you render your own media, use `Roster` in place of `Room`. It watches announcements without opening players or subscribing to metadata. Observe `participants` for joins and leaves and each participant's `camera` and `screen` signals for path changes. A participant listed before the connection dropped, whose broadcast stays live, is kept across the reconnect on protocol versions that report an initial set. On others it may leave and rejoin.

```ts
import { Roster } from "@moq/room";
import { Effect } from "@moq/signals";

const roster = new Roster({ origin: connection.origin, identity });
const view = new Effect((effect) => {
	for (const [id, paths] of effect.get(roster.out.participants)) {
		console.log(id, effect.get(paths.camera), effect.get(paths.screen));
	}
});

// When leaving:
view.close();
roster.close();
```

`Local` serves metadata on its camera broadcast. To serve metadata on a `Publish.Broadcast` you manage yourself, keep the handle returned by `Metadata.serve`:

```ts
import { Metadata } from "@moq/room";
import { Signal } from "@moq/signals";

const user = Metadata.userFields({ name: "Alice" });
const preview = new Signal<Metadata.Preview>({ video: true });
const metadata = Metadata.serve(broadcast, { user, preview });
user.name.set("Alice Chen");
// When done serving metadata:
metadata.close();
```

Closing the handle finishes the two metadata tracks and removes their catalog entries. The broadcast stays live, and app-owned `hang` entries such as a location track remain in the catalog.
Each broadcast can serve metadata once. A second call to `Metadata.serve` on the same broadcast throws, even after closing the handle. Use a new broadcast to serve again.

Room chat is the JSON window track `Chat.TRACK` (`"chat"`). `Paths` parses and builds the `{identity}/{camera|screen}.hang` paths for an app that reads announcements itself.

```ts
import { Chat } from "@moq/room";

const producer = Chat.Producer.create(broadcast);
producer.send("hello");

const consumer = Chat.Consumer.subscribe(broadcast.consume());
const event = await consumer.next(); // { value: push, pop, or skip, at: when it was sent }
// Call producer.close() and consumer.close() when done.
```

A conferencing demo (no memes, no 3D, no chat UI) lives at [`demo/web/src/meet.html`](https://github.com/moq-dev/moq/blob/main/demo/web/src/meet.html).

Room members start unmuted, like `@moq/watch`'s `Player`; call `member.muted.set(true)` to silence one. Chat uses uncompressed JSON strings, a retained ten-second window with push/pop/skip events; it is not compatible with the raw UTF-8 iroh-live track. Empty normalized identities are rejected by `claims`.
