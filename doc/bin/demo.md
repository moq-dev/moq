---
title: Demos
description: "Runnable MoQ demos: web player/publisher, rooms, MoQ Boy, a world model, CARLA, and hang.live"
---

# Demos

The web demo runs locally from a `moq-dev/moq` checkout (inside `nix develop`). The standalone application demos (MoQ Boy, World model, and CARLA) live in [`moq-dev/demos`](https://github.com/moq-dev/demos), and most are hosted live at [moq.dev](https://moq.dev).

## Web demo

```bash
just   # starts local relay + Big Buck Bunny + web UI at http://localhost:5173/watch.html
```

A Vite app in [`demo/web/`](https://github.com/moq-dev/moq/tree/main/demo/web) demonstrating [`<moq-watch>`](/lib/js/watch), [`<moq-publish>`](/lib/js/publish), and [`@moq/room`](/lib/js/room) (`meet.html` multi-party rooms). Run `just web serve https://cdn.moq.dev/anon` to target the public test relay.

## MoQ Boy

A crowd-controlled Game Boy Color ([moq.dev/boy](https://moq.dev/boy), [`moq-dev/demos/boy`](https://github.com/moq-dev/demos/tree/main/boy)).

Demonstrates on-demand emulation/encoding (pauses when nobody watches), prefix discovery, and bidirectional JSON command/status tracks alongside live video and audio on one connection.

## World model

An interactive 3D world that every viewer steers together ([`moq-dev/demos/world`](https://github.com/moq-dev/demos/tree/main/world)).

The viewer breaks its input-to-canvas latency into render, encode, network, and decode stages. The reference world renders on the CPU, so it needs no GPU.

To plug in your own world model, publish the same tracks through a relay. [`world_model.py`](https://github.com/moq-dev/moq/blob/main/py/moq-rs/examples/world_model.py) does it from Python: replace its `step` function with your PyTorch model. The [README](https://github.com/moq-dev/demos/blob/main/world/web/README.md) documents each track.

## CARLA

Teleoperation of simulated trucks ([moq.dev/carla](https://moq.dev/carla), [`moq-dev/demos/carla`](https://github.com/moq-dev/demos/tree/main/carla), Linux + NVIDIA GPU for the simulator; browser viewer runs anywhere). Demonstrates GPU-resident encoding on demand, shared multi-driver steering controls, and live telemetry.

## hang.live

[hang.live](https://hang.live) is a live MoQ showcase: open-source spatial video conferencing built on [`@moq/room`](/lib/js/room), with no WebRTC. Start a room and open its link in a second tab to join as another guest, no account needed. Drag and zoom tiles for everyone in the room, and turn on **Inspect MoQ** to see each tile's live tracks and simulcast switches. The source is in [`moq-dev/hang.live`](https://github.com/moq-dev/hang.live).
