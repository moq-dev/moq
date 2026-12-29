---
title: GStreamer Plugin
description: Publish and subscribe to MoQ broadcasts with moqsink and moqsrc
---

# GStreamer Plugin

Provides two GStreamer elements: **`moqsink`** publishes a pipeline to a relay, and **`moqsrc`** subscribes to a broadcast and exposes one source pad per rendition (`video_0`, `audio_0`, ...).

## Install

Install via `apt install gstreamer1.0-moq` or `dnf install gstreamer1-moq` ([Install](/setup/install)), `brew install moq-dev/tap/moq-gst` (adding `$(brew --prefix moq-gst)/lib/gstreamer-1.0` to `GST_PLUGIN_PATH_1_0`), Nix, or `cargo build -p moq-gst` (adding the build's output directory to `GST_PLUGIN_PATH_1_0`).

## Quick examples

```bash
# Play the public test stream
gst-launch-1.0 -e \
  moqsrc name=s url=https://cdn.moq.dev/demo broadcast=bbb.hang \
  s.video_0 ! queue ! decodebin3 ! videoconvert ! autovideosink \
  s.audio_0 ! queue ! decodebin3 ! audioconvert ! autoaudiosink

# Publish an H.264 test pattern
gst-launch-1.0 -e videotestsrc is-live=true ! x264enc tune=zerolatency ! h264parse \
  ! video/x-h264,stream-format=byte-stream,alignment=au ! mux.sink_0 \
  moqsink name=mux url=https://cdn.moq.dev/anon broadcast=<your-name>.hang
```

Use `http://` only for local dev relays (automatic self-signed fingerprint pinning); use `https://` in production. Inspect all properties with `gst-inspect-1.0 moq`.

## moqsink

Supported request pads (`sink_%u`):

| Kind | Caps |
| --- | --- |
| Video | `video/x-h264`, `video/x-h265`, `video/x-av1`, `video/x-vp8`, `video/x-vp9` |
| Audio | `audio/mpeg` (AAC, MP3), `audio/x-opus` |
| Captions | `text/x-raw` (one WebVTT cue per buffer with PTS and duration) |
| Raw data | `application/octet-stream` (named track, one group per buffer) |

Key properties:

- **Element**: `url`, `broadcast`, `linger` (ms to stay announced after EOS, default `30000`), `cache-expiry` (ms, default `30000`), `connect-version`, `connect-tls-insecure`, `connect-websocket-enabled`, `connect-idle-timeout`, `quic-ping-interval` (ms, default `0`), `quic-keylog` (reads `SSLKEYLOGFILE`), plus read-only `status`, `connected`, `moq-version`, `estimated-send-rate`, `estimated-recv-rate`, `connection-stats`, and `sessions`.
- **Per-pad**: `track` (custom track name), `container=loc` (use [LOC](/concept/standard#loc) instead of legacy hang), `track-demand` (observe viewer demand and bandwidth grants to gate upstream encoders; keep encoding while it is null, since media needs a first frame before viewers can find it, then follow `wanted`), `bandwidth-ceiling`, and read-only `track-status` / `track-error`.
- Each pipeline run publishes under a fresh [identity](/concept/moq-lite#publisher-identities) and reconnects automatically after the initial session succeeds.

## moqsrc

Dynamically creates pads (`video_0`, `audio_0`, ...) for enabled renditions in the catalog (link pads by name rather than bare `moqsrc ! decodebin3`, which links only the first pad).

- Follows publisher restarts and relay reconnects automatically on the same pads.
- Set `max-delay` (ms, default `1000`) to tune how far behind live groups are skipped under congestion.
- Shares the same `url`, `broadcast`, and `connect-*` properties as `moqsink`.

Debug with `GST_DEBUG=*:4` and `RUST_LOG=debug`.
