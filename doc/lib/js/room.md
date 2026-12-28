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
    connection,
    identity: Path.from("alice"),
    user: { name: "Alice" },
    enabled: true,
});
local.camera.enabled.set(true);

const room = new Room({
    connection,
    identity: Path.from("alice"),
});
```

- **Local media**: `Local` wraps [`@moq/publish`](/lib/js/publish#encoding) (camera HD/SD simulcast, mic with mute-as-comfort-noise, screen share, optional stats/echo). Viewers need publish access under `echoPath`: a prefix like `viewers` is shared by camera and screen, so give each player its own echo name, while `""` keeps feedback under each broadcast's own path. `echoPath` is deprecated: 0.23.0 replaces it with `feedbackPath`.
- **Encoder failures**: `local.camera.error` and `local.screen.error` report video that stopped encoding while the device stays live; call `local.camera.retry()` or `local.screen.retry()` to restart it. `local.microphone` and `local.screen.audio` have the same `error` and `retry()` for audio.
- **Audio waiting for a gesture**: `local.microphone.blocked` and `local.screen.audio.blocked` are true while the browser holds audio capture until the page's first click or keypress, so ask the user for one.
- **Remote participants** appear in `room.out.remotes`, keyed by participant ID. Each `Remote` exposes separate `out.camera` and `out.screen` members. Attach a canvas with `member.video.canvas.set(canvas)`, mute with `member.audio.muted.set(true)`, and read stats from `member.player`. `member.video` and `member.audio` are the player's own [controls](/lib/js/watch#without-the-element), so `volume`, `pan`, and `target` are there too.
- **Chat**: `Chat` adds a text chat track with ten seconds of history; see [Chat](#chat).
- **Bundled apps and strict CSP**: host assets and call both `Watch.assets()` and `Publish.assets()`; see [watch](/lib/js/watch#hosted-assets) and [publish](/lib/js/publish#hosted-assets).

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
            const name = remote.user.name.peek();
            if ("checkpoint" in next.value) {
                for (const message of next.value.checkpoint.records) console.log(name, message);
            } else if ("push" in next.value) {
                console.log(name, next.value.push.value);
            }
        }
    });
}
```

Working demo, without chat: [`demo/web/src/meet.ts`](https://github.com/moq-dev/moq/blob/main/demo/web/src/meet.ts). Full API: [`js/room/README.md`](https://github.com/moq-dev/moq/blob/main/js/room/README.md).
