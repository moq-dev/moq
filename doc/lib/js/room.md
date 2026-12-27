---
title: "@moq/room"
description: Headless multi-participant conferencing rooms over MoQ
---

# @moq/room

[![npm](https://img.shields.io/npm/v/@moq/room)](https://www.npmjs.com/package/@moq/room)
[![API](https://img.shields.io/badge/API-reference-blue)](/lib/js/api/room)

A room is a relay path prefix. Joining means connecting to that prefix (with a scoped token from `claims(room, identity)`), discovering participants from MoQ announcements, and publishing `{identity}/camera.hang` and `{identity}/screen.hang`.

```ts
import { Local, Room } from "@moq/room";
import { Connection, Path } from "@moq/net";

// Your backend authenticates Alice and signs claims("meet/demo", "alice").
// Keep the signing key on the server. This endpoint returns the JWT as text.
const response = await fetch("/api/rooms/meet/demo/token", { method: "POST" });
if (!response.ok) throw new Error("Could not join the room");
const connection = new Connection({
    url: new URL("https://relay.example.com/meet/demo"),
    tokens: [await response.text()],
    enabled: true,
});

const local = new Local({
    origin: connection.origin,
    bandwidth: connection.allocator,
    identity: Path.from("alice"),
    user: { name: "Alice" },
});
local.enabled.set(true);
local.camera.enabled.set(true);

const room = new Room({
    origin: connection.origin,
    viewers: connection.viewers,
    identity: Path.from("alice"),
});
```

- **Local media**: `Local` wraps [`@moq/publish`](/lib/js/publish#encoding) (camera HD/SD simulcast, mic with mute-as-comfort-noise, screen share, optional stats/echo). Viewers need publish access under `echoPath`: a prefix like `viewers` is shared by camera and screen, so give each player its own echo name, while `""` keeps feedback under each broadcast's own path. `echoPath` is deprecated: 0.23.0 replaces it with `feedbackPath`.
- **Encoder failures**: `local.camera.error` and `local.screen.error` report video that stopped encoding while the device stays live; call `local.camera.retry()` or `local.screen.retry()` to restart it. `local.microphone` and `local.screen.audio` have the same `error` and `retry()` for audio.
- **Audio waiting for a gesture**: `local.microphone.blocked` and `local.screen.audio.blocked` are true while the browser holds audio capture until the page's first click or keypress, so ask the user for one.
- **Remote participants** appear in `room.out.remotes`, keyed by participant ID. Each `Remote` exposes separate `out.camera` and `out.screen` members. Attach a canvas with `member.canvas.set(canvas)`, mute with `member.muted.set(true)`, and read stats from `member.player`.
- **Custom rendering** uses the same player. With the default `"20%"` margin, a member without a canvas downloads no video. Set `member.visible.set("always")` to [consume frames directly](/lib/js/watch#custom-rendering) and `member.target.set({ width: 640 })` to limit the tile's desired width.
- **Stereo audio** follows each tile. Use `member.pan.set(-0.5)` to move sound left. `undefined` bypasses the panner, while `0` centers it and lowers mono audio by about 3 dB per channel.
- **Chat**: `Chat` adds a text chat track with ten seconds of history; see [Chat](#chat).
- **Bundled apps and strict CSP**: host assets and call both `Watch.assets()` and `Publish.assets()`; see [watch](/lib/js/watch#hosted-assets) and [publish](/lib/js/publish#hosted-assets).

## Screen sharing and on-demand encoding

By default, both broadcasts use `onDemand: "retain"`. Video encodes continuously while published, so late viewers can fetch recent frames. Audio waits for a subscriber and retains raw samples. Choose `"off"` to encode both continuously or `"all"` to make video wait too. With `"all"`, viewers miss video from before the first subscription. Capture stays open in every mode.

Set `onDemand` on `Local` or override it per broadcast with `camera.onDemand` or `screen.onDemand`. Each accepts a value or a signal. For example, keep the camera on the default and let viewers request a detailed screen image for text or smoother motion at a lower resolution.

```ts
const local = new Local({
    origin: connection.origin,
    bandwidth: connection.allocator,
    identity: Path.from("alice"),
    screen: {
        onDemand: "all",
        video: {
            constraints: { width: { max: 3840 }, height: { max: 2160 }, frameRate: { ideal: 60 } },
            renditions: {
                "video/uhd": { maxPixels: 3840 * 2160, frameRate: 15 },
                "video/hd": { maxPixels: 1920 * 1080, frameRate: 60 },
                "video/sd": { maxPixels: 960 * 540, frameRate: 30 },
            },
        },
    },
});
local.enabled.set(true);
// Call from a user gesture to open the picker.
shareButton.onclick = () => local.screen.enabled.set(true);
```

The picker normally requests at most 1920×1080 and prefers 30 fps. All renditions share that capture, so their resolution and frame rate depend on the selected surface and browser. A custom map replaces the default `video/hd` (1080p) and `video/sd` (540p) tracks. Supply at least one nonempty name and avoid `audio` and `catalog.json`.

## Chat

Chat is one more track on the broadcast that carries your camera, so it needs no extra token grant. Messages carry no sender: whose broadcast they arrive on says who wrote them.

```ts
import { Chat, type Remote } from "@moq/room";
import { Effect } from "@moq/signals";

const ui = new Effect();

// Send on your own broadcast.
ui.run((effect) => {
    const broadcast = effect.get(local.camera.broadcast.out.active);
    if (!broadcast) return;
    const chat = Chat.Producer.create(broadcast);
    effect.cleanup(() => chat.close());
    effect.event(form, "submit", (event) => {
        event.preventDefault();
        chat.send(input.value);
    });
});

// Read each remote's. Run this once per remote: a new subscription repeats the retained messages.
function read(effect: Effect, remote: Remote) {
    const camera = effect.get(remote.out.camera);
    const broadcast = camera && effect.get(camera.player.broadcast.out.active);
    if (!broadcast) return;
    const chat = Chat.Consumer.subscribe(broadcast);
    effect.cleanup(() => chat.close());
    effect.spawn(async () => {
        for (let next; (next = await chat.next()); ) {
            if ("push" in next.value) console.log(remote.user.name.peek(), next.value.push.value);
        }
    });
}
```

Working demo, without chat: [`demo/web/src/meet.ts`](https://github.com/moq-dev/moq/blob/main/demo/web/src/meet.ts). Full API: [`js/room/README.md`](https://github.com/moq-dev/moq/blob/main/js/room/README.md).
