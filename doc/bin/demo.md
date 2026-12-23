---
title: Demos
description: "Runnable MoQ demos: web player/publisher, rooms, relay-free interactive video, MoQ Boy, CARLA, and hang.live"
---

# Demos

Every demo here except [hang.live](#hang-live) runs locally from a checkout (inside `nix develop`), and most are hosted live at [moq.dev](https://moq.dev).

## Web demo

```bash
just   # starts local relay + Big Buck Bunny + web UI at http://localhost:5173/watch.html
```

A Vite app in [`demo/web/`](https://github.com/moq-dev/moq/tree/main/demo/web) demonstrating [`<moq-watch>`](/lib/js/watch), [`<moq-publish>`](/lib/js/publish), and [`@moq/room`](/lib/js/room) (`meet.html` multi-party rooms). Run `just web serve https://cdn.moq.dev/anon` to target the public test relay.

## Relay-free interactive video

`just relay-free` ([`demo/relay-free`](https://github.com/moq-dev/moq/tree/main/demo/relay-free)) runs a direct browser-to-producer MoQ session (WASD + mouse controls up, live rendered video down) with end-to-end input-to-canvas latency measurements.

## MoQ Boy

A crowd-controlled Game Boy Color ([moq.dev/boy](https://moq.dev/boy), [`demo/boy`](https://github.com/moq-dev/moq/tree/main/demo/boy)):

```bash
just boy                        # relay + emulator + browser viewer
just boy start path/to/game.gb  # run your own ROM
```

Demonstrates on-demand emulation/encoding (pauses when nobody watches), prefix discovery, and bidirectional JSON command/status tracks alongside live video and audio on one connection.

## CARLA

Teleoperation of simulated trucks ([`demo/carla`](https://github.com/moq-dev/moq/tree/main/demo/carla), Linux + NVIDIA GPU for the simulator; browser viewer runs anywhere). Demonstrates GPU-resident encoding on demand, shared multi-driver steering controls, and live telemetry.

## hang.live

[hang.live](https://hang.live) is a live MoQ showcase: open-source spatial video conferencing built on [`@moq/room`](/lib/js/room), with no WebRTC. Start a room and open its link in a second tab to join as another guest, no account needed. Drag and zoom tiles for everyone in the room, and turn on **Inspect MoQ** to see each tile's live tracks and simulcast switches. The source is in [`moq-dev/hang.live`](https://github.com/moq-dev/hang.live).
