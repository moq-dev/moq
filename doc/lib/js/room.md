---
title: "@moq/room"
description: Headless multi-participant rooms over MoQ
---

# @moq/room

[![npm](https://img.shields.io/npm/v/@moq/room)](https://www.npmjs.com/package/@moq/room)
[![API](https://img.shields.io/badge/API-reference-blue)](/lib/js/api/room)

A room is a path prefix. There is no service and no storage: joining is minting
a moq-auth token rooted at that prefix and dialing the relay. Participants are
discovered from the announce stream. Identity is the path before `camera.hang` /
`screen.hang`. Each participant publishes `{identity}/camera.hang` (camera + mic, hd/sd)
and `{identity}/screen.hang` (screenshare).

```ts
import { claims, Local, Room } from "@moq/room";
import { Connection, Path } from "@moq/net";
import { Key } from "@moq/auth";

const token = await Key.sign(key, claims("meet/demo", "alice"));
const connection = new Connection({
    url: new URL(`https://relay.example.com/meet/demo?jwt=${token}`),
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

`Local` publishes through `Publish.Broadcast`, which
[encodes while enabled](/lib/js/publish#encoding): while `camera.enabled` is on,
the camera's hd and sd renditions encode even when nobody in the room watches,
so a member who arrives late can fetch the last few seconds. While
`microphone.enabled` is on, the microphone keeps raw audio and encodes it once
someone listens. Turn either off to stop that capture. Turning the microphone
off mutes it rather than removing it, so listeners stay subscribed and hear
the next word at once. `Local` also takes `stats`, `probe`, `sample`, and
`echoPath`, which it passes to both broadcasts (`local.camera.broadcast` and
`local.screen.broadcast`). A path such as `viewers` resolves to the same
`{identity}/viewers` prefix for both, so a viewer watching both gives each player
its own echo name. The empty reference `""` keeps each broadcast's feedback under
its own path instead. Either way, viewers need tokens that let them publish there.

On a public prefix, skip the token and dial that path directly. The conferencing
demo at [`demo/web`](https://github.com/moq-dev/moq/tree/main/demo/web) (`meet.html`)
does that under `anon/meet/{room}`.

`room.out.remotes` maps each identity to a `Remote`, whose `out.camera` and
`out.screen` are its live members. Each member exposes its `Watch.Player` as
`member.player` and starts unmuted. Display video with
`member.canvas.set(canvas)` and silence it with `member.muted.set(true)`;
`member.player` reports the playing timestamps and receive stats. `Chat` adds a text chat track with a
short retained history.

Under a CSP that refuses `blob:`, host the worklets and worker as described
for [watch](/lib/js/watch#strict-csp) and [publish](/lib/js/publish#strict-csp),
then call both `Watch.assets()` and `Publish.assets()`.

See the package [README](https://github.com/moq-dev/moq/blob/main/js/room/README.md)
for the full API.
