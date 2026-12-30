---
title: Media, Codecs & Latency
description: Practical codec compatibility, ABR strategies, encoder tuning, and latency controls across browsers and native clients
---

# Media, Codecs & Latency

MoQ is codec-agnostic: relays forward opaque frames without inspecting them. Playback compatibility and latency are determined by what the publisher encodes and what the subscriber buffers.

## Codec compatibility

Start with **H.264 + Opus** if you want playback everywhere without transcoding.

| Codec | Chrome / Edge | Firefox | Safari / iOS | `moq play` (native) | Notes |
| --- | --- | --- | --- | --- | --- |
| **H.264 (AVC)** | Yes | Yes | Yes | Yes | Best universal baseline; hardware encode/decode almost everywhere. |
| **H.265 (HEVC)** | Yes (HW) | Partial | Yes | Yes (HW) | Great compression on Apple/mobile; check desktop Linux/Firefox HW support. |
| **VP9** | Yes | Yes | Partial | Builds with the `vpx` feature | Strong WebCodecs support in Chromium/Firefox; inconsistent on iOS. |
| **AV1** | Yes | Yes | Newer Apple HW | NVIDIA / Jetson (Linux) | Best bitrate efficiency; slower software encode without recent GPUs. |
| **Opus** | Yes | Yes | Yes (via `@moq/libav` fallback where needed) | Yes | Best default for low-latency audio and voice. |
| **AAC** | Yes | Yes | Yes | Yes | Use when ingesting RTMP/RTSP/HLS sources without re-encoding audio. |

`@moq/watch` and `@moq/publish` automatically load [`@moq/libav`](/lib/js/api/libav) when a browser lacks native WebCodecs audio: it decodes Opus and AAC, but encodes only Opus. For HLS export (`moq export hls`), CMAF players must support the broadcast's original codecs (H.264 + AAC is safest for legacy HLS).

## Adaptive bitrate (ABR)

`<moq-watch>` automatically picks the highest rendition that fits the viewer's canvas size (`ResizeObserver`) and estimated bandwidth, switching seamlessly at group boundaries. Choose how you produce multiple renditions:

| Strategy | Tool | Best for |
| --- | --- | --- |
| **Browser simulcast** | [`@moq/publish`](/lib/js/publish#without-the-element) or [`@moq/room`](/lib/js/room) | Conferencing and browser publishing; adds SD/HD encoders in the tab. |
| **OBS simulcast** | [OBS plugin](/bin/obs#simulcast-renditions) + `@moq/obs` | Creator streaming when the publisher has enough upload bandwidth. |
| **On-demand transcoding** | [`moq transcode`](/bin/cli/transcode) or a managed transcoding service | Single high-bitrate uplink (RTMP/SRT/OBS/camera) with ABR rungs encoded only while viewers subscribe. |

Because MoQ is pull-based, an unwatched rendition costs zero downstream bandwidth, and with `moq transcode` (or `--video demand` in `moq import capture`) it costs zero encoder CPU/GPU until someone subscribes.

## Low-latency encoder checklist

If your stream has unexpected latency or stalls on join, check the publisher's encoder first:

1. **Disable B-frames.** B-frames require reordering and add multiple frames of decode delay before display.
2. **Disable encoder lookahead.** Rate-control lookahead buffers frames before emitting them.
3. **Set keyframe interval (GOP) to 1 to 2 seconds.** Each keyframe starts a new MoQ group; shorter GOPs mean faster join, faster ABR switching, and faster recovery from stalls at a modest bitrate cost.

The [OBS plugin](/bin/obs) and [`@moq/publish`](/lib/js/publish) configure low-latency defaults automatically. When piping from FFmpeg, pass low-latency flags explicitly:

```bash
ffmpeg -re -i input.mp4 \
    -c:v libx264 -preset veryfast -tune zerolatency -bf 0 -g 60 -keyint_min 60 \
    -c:a libopus -b:a 96k \
    -f mpegts -pes_payload_size 0 -muxdelay 0 - | \
    moq --connect https://relay.example.com/anon --broadcast live.hang import ts
```

## Latency and buffer controls

Different knobs control different parts of the pipeline:

| Knob | Where | What it controls |
| --- | --- | --- |
| `delay="auto"` / `--delay auto` (default) | `<moq-watch>` / `moq play` | Adaptive [jitter](/concept/audio-jitter) buffer: tracks arrival jitter across audio and video, grows during stalls, and shrinks back smoothly. Bound it with `delay-min`/`delay-max` (`--delay-min`/`--delay-max`). |
| `delay="300ms"` / `--delay 300ms` | `<moq-watch>` / `moq play` | Fixed playout buffer behind live. Smaller = lower latency, less headroom for network jitter. |
| `delay="instant"` | `<moq-watch>` | Paint video frames immediately with audio disabled (ideal for camera walls and teleop video). |
| `stretch="200ms"` / `--stretch 200ms` | `<moq-watch>` / `moq play` | Max audio lag absorbed by time-stretching before skipping forward (`"0"` disables). |
| `lookahead="30s"` / `--lookahead 30s` | `<moq-watch>` / `moq play` | Buffer ahead of live for faster-than-real-time bursts (e.g., AI TTS). Keep `0` for normal live streams. |
| `--max-age 30s` | `moq import` | How long past groups stay available to late joiners, seeking, and HLS. A relay can drop them sooner when its [cache](/bin/relay/config#cache) is short on memory or they sit idle. **Does not add playback latency.** |

## Measuring quality

Turn on publisher reports and viewer feedback to measure glass-to-glass health instead of guessing:

- **CLI**: publish with `--report --echo-path viewers`, then inspect live grades with `moq ... export health` and `moq ... export echo` ([CLI reports](/bin/cli/reports)).
- **Browser**: set `stats` and `echo-path="viewers"` on `<moq-publish>`, set `echo="<viewer-id>"` on `<moq-watch>`, observe `el.out.quality` / `el.out.state` locally, or read `player.feedback()` on headless `Watch.Player` ([Stats](/concept/stats#media-reports)).

`.echo` feedback is deprecated: 0.23.0 replaces it with `feedback` over `LISTEN`/`PUBLISH`.
