---
title: moq import
description: Publish containers, elementary streams, raw files, IP cameras, and a test pattern to MoQ
---

# moq import

- **Stdin formats (`ts`, `fmp4`, `mp4`, `flv`, `h264`)**: preserve source timestamps and publish as fast as stdin delivers (use `ffmpeg -re` for real-time file playback). Raw `h264` carries no timestamps, so its frames are stamped as they arrive. The wrong container fails at once, naming the `import` format to use instead. Use `import fmp4 --cmaf` to preserve CMAF fragments verbatim. For regular MP4 files with `moov` at the end (>64 MiB), move `moov` first with `ffmpeg -i in.mp4 -c copy -movflags +faststart out.mp4`. See [MPEG-TS](/bin/ts) for TS specifics.
- **Gateways & archives**: `import` also covers [RTMP](/bin/rtmp), [SRT](/bin/srt), [RTSP](/bin/rtsp), [WebRTC](/bin/webrtc), [HLS](/bin/hls), [capture](/bin/cli/capture), and [archives](/bin/cli/archive).
- **Gateway memory**: each publisher a gateway takes (RTMP, SRT, RTSP, WebRTC, or HLS) holds at most 256 MiB, plus the frame being written, across the newest groups of its tracks. Past that it loses its own cached frames, never another publisher's, and keeps publishing.
- **Metrics**: pass `import --metrics <path>` (or `import raw --metrics <path>`, not both) to record a versioned NDJSON session summary (`schema.session` and, when a transport is negotiated, `schema.transport`).

## Test pattern

Every default build can publish a test stream with no FFmpeg, file, or device:

```bash
moq --connect https://relay.example.com/anon --broadcast test.hang import testsrc
moq ... import testsrc --width 640 --height 360 --fps 15 --bitrate 500000    # default 1280, 720, 30, and a bitrate to match
moq ... import testsrc --duration 10s             # finish instead of running until stopped
moq ... import testsrc --demand --audio demand    # start with the first viewer, encode only while watched
```

It shows scrolling color bars, the time, and a frame counter, and plays a 440 Hz beep as each second starts (`--audio off` leaves it out). The time is UTC on the clock the catalog advertises, so comparing it with a synchronized clock beside the player reads off the end-to-end latency. If the encoder can't keep up, it skips pictures rather than falling behind, and the counter jumps.

[`moq play --render terminal`](/bin/cli/play) watches it without leaving the terminal.

## Raw files

Every default build can pace raw Y4M video and/or WAV audio files into the native encoders without devices. Encoding prefers hardware and falls back to pure-Rust software H.264; a build with `openh264` has a faster fallback:

```bash
moq ... import raw --video-file in.y4m --audio-file in.wav
moq ... import raw --video-file in.y4m --loop    # publish a clip forever
moq ... import raw --video-file in.y4m --demand  # wait for a subscriber before pacing
```

Y4M must be progressive 8-bit 4:2:0 at an even size, and WAV 48 kHz 16-bit PCM or 32-bit float, mono or stereo. `--audio-kind voice` tunes the audio for speech and sends nothing through its silences; the default `music` codes the whole file. Supports the same `--bitrate`, `--audio-bitrate`, `--codec`, `--rendition`, `--hardware`, `--software`, `--vaapi-device`, and `--v4l2-encoder` flags as `import capture`. Unlike a capture, where scaled renditions encode only while watched, every `--rendition` encodes from the start while the connection can fund it, so late viewers can fetch the recent past. With `--demand`, each one encodes only while watched.

## Retention

- **`import --max-age`** (default `30s`): how long superseded groups stay fetchable for late joiners and HLS. Above `30s`, the publisher also caches them that long, memory permitting. Does not add playback latency. `import archive` rejects `--max-age`.
- **`import --linger`** (default `30s`): keeps a cleanly finished broadcast announced after EOF so late subscribers can drain the tail (`0s` closes immediately; Ctrl-C ends cleanly without lingering). A gateway lingers after a clean end such as an RTMP unpublish, SRT end, or WHIP `DELETE`; a dropped connection closes the broadcast at once. `import rtsp`, `import archive`, `import capture`, `import raw --loop`, and `import testsrc` without `--duration` take no linger.
