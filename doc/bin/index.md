---
title: Applications
description: Ready-to-run tools built on MoQ
---

# Applications

Everything here is a binary or plugin you can run without writing code. See
[Install](/setup/install) for packages. For a complete local session, start
with [Quick start](/setup/); to adapt an integration, see [Examples](/setup/examples).
Once connected, [Inspect a relay](/bin/inspect) shows what it is receiving.

## Core

| Tool | Use it to |
| --- | --- |
| [moq-relay](/bin/relay/) | Route, cache, and fan out broadcasts. Authenticate with JWTs, cluster across regions, publish stats. |
| [moq-cli](/bin/cli) | Move media in and out of MoQ: pipe FFmpeg in, play natively, capture a camera or screen, transcode, mint tokens. |
| [moq-studio](/bin/studio) | Compose cameras, screens, images, and other broadcasts into scenes on the GPU and go live. |
| [moq-bench](https://github.com/moq-dev/moq/tree/main/rs/moq-bench) | Load-test your relay with synthetic publishers and subscribers, and record what the load costs on its host with `moq-bench host` (Linux only). Not published to crates.io: install with `cargo install --git https://github.com/moq-dev/moq moq-bench`. |

## Gateways

Each ships inside `moq-cli` as `moq import <gateway>`, and all but RTSP as `moq export <gateway>`.

| Gateway | Direction |
| --- | --- |
| [RTMP](/bin/rtmp) | Accept RTMP/E-RTMP pushes from OBS or FFmpeg; serve RTMP plays; restream to Twitch-style endpoints. |
| [SRT](/bin/srt) | Accept SRT contribution; serve SRT to players; pull from or push to a remote SRT endpoint. |
| [WebRTC](/bin/webrtc) | WHIP ingest and WHEP playback in either HTTP role. |
| [HLS](/bin/hls) | Serve HLS and DASH once the catalog declares a join interval, or import a live HLS playlist. |
| [RTSP](/bin/cli#import) | Pull an IP camera's H.264/H.265 and AAC from its own network. |

## Plugins

| Plugin | Use it to |
| --- | --- |
| [OBS Studio](/bin/obs) | Stream from OBS to a relay, or bring a broadcast into a scene as a source. |
| [GStreamer](/bin/gstreamer) | `moqsink` and `moqsrc` elements for any pipeline. |

## Demos

The [web demo and MoQ Boy](/bin/demo) are runnable examples of browser
playback, publishing, and bidirectional input.

To embed MoQ in your own program, use a [library](/lib/) instead.
