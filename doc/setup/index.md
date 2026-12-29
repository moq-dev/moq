---
title: Quick Start
description: Run the MoQ demo locally or against the public relay
---

# Quick Start

The default demo starts a relay, publishes a test video, and opens the web
player. Everything runs on your machine, but the relay listens on every network
interface with anonymous access, so other devices on your network can reach it.

```bash
git clone https://github.com/moq-dev/moq
cd moq
```

## With Nix (recommended)

Install [Nix](https://nixos.org/download.html) with flakes enabled, then:

```bash
nix develop --command just
```

The dev shell pins every tool the repository uses. With
[nix-direnv](https://github.com/nix-community/nix-direnv), entering the
directory loads the shell and the command becomes `just`.

## Without Nix

Install [Just](https://github.com/casey/just),
[Rust](https://www.rust-lang.org/tools/install), [Bun](https://bun.sh/),
[uv](https://docs.astral.sh/uv/), and
[FFmpeg](https://ffmpeg.org/download.html), then:

```bash
just
```

Run `just install` only when contributing and running `just check` or `just fix` outside Nix.

Windows users should run `.\sh\setup.bat` from the repository root first; see [Development](/setup/dev#windows).

## What starts

1. [moq-relay](/bin/relay/) on the first free port starting at `localhost:4443`, with a generated certificate and anonymous access.
2. [moq-cli](/bin/cli) publishing Big Buck Bunny through the relay.
3. The [web demo](/bin/demo) at [localhost:5173/watch.html](http://localhost:5173/watch.html), where you can watch the stream or publish your camera.

## Skip the relay

A public test relay runs at `https://cdn.moq.dev/anon`. Anything published
there is public and discoverable, so pick a unique name and don't publish
private media.

```bash
# Publish a file, then open https://moq.watch/anon/<your-name>.hang
ffmpeg -re -i video.mp4 -c copy -f mpegts - | \
    moq --connect https://cdn.moq.dev/anon --broadcast <your-name>.hang import ts
```

Every client, in every language, connects the same way: a relay URL whose path
scopes [authentication](/bin/relay/auth), plus a broadcast name. Use `.hang`
for a hang catalog or `.msf` for [MSF](/concept/standard#msf).

## Next steps

- Find an [example](/setup/examples) to adapt, or use [Troubleshooting](/setup/troubleshooting) if the demo fails.
- [Install](/setup/install) the relay and CLI as packages instead of building them.
- Publish from [OBS](/bin/obs), [GStreamer](/bin/gstreamer), or an [RTMP, SRT, or WebRTC gateway](/bin/#gateways).
- Embed a player with the [web components](/lib/js/) ([React/Vue/Svelte](/lib/js/frameworks)) or pick a [library](/lib/).
- Set up [Authentication](/guide/auth), tune [Media & latency](/guide/media), and check [Hosting & proxies](/setup/hosting) before [deploying](/setup/prod).
