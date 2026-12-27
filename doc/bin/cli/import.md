---
title: moq import
description: Publish containers, elementary streams, raw files, and IP cameras to MoQ
---

# moq import

- **Stdin formats (`ts`, `fmp4`, `mp4`, `flv`, `h264`)**: preserve source timestamps and publish as fast as stdin delivers (use `ffmpeg -re` for real-time file playback). Raw `h264` carries no timestamps, so its frames are stamped as they arrive. The wrong container fails at once, naming the `import` format to use instead. Use `import fmp4 --cmaf` to preserve CMAF fragments verbatim. For regular MP4 files with `moov` at the end (>64 MiB), move `moov` first with `ffmpeg -i in.mp4 -c copy -movflags +faststart out.mp4`. See [MPEG-TS](/bin/ts) for TS specifics.
- **RTSP (`import rtsp`)**: pulls H.264/H.265 + AAC from IP cameras over outbound RTSP without re-encoding and reconnects automatically on drops. See [IP camera dashboards](/concept/use-case/cameras).
- **Gateway memory**: each publisher a gateway takes (RTMP, SRT, RTSP, WebRTC, or HLS) holds at most 256 MiB, plus the frame being written, across the newest groups of its tracks. Past that it loses its own cached frames, never another publisher's, and keeps publishing.

```bash
moq --connect https://relay.example.com/anon --broadcast camera.hang \
    import rtsp --connect rtsp://admin:secret@192.168.1.64/stream1
```

## Raw files

Every default build can pace raw Y4M video and/or WAV audio files into the native encoders without devices; video encoding requires an available hardware encoder or a build with `openh264` or `kodecs-h264-encode`:

```bash
moq ... import raw --video-file in.y4m --audio-file in.wav
moq ... import raw --video-file in.y4m --loop    # publish a clip forever
moq ... import raw --video-file in.y4m --demand  # wait for a subscriber before pacing
moq ... import raw --video-file in.y4m --metrics start.ndjson
```

Y4M must be progressive 8-bit 4:2:0 at an even size, and WAV 48 kHz 16-bit PCM or 32-bit float, mono or stereo. `--audio-kind voice` tunes the audio for speech and sends nothing through its silences; the default `music` codes the whole file. Supports the same `--bitrate`, `--audio-bitrate`, `--codec`, `--rendition`, `--hardware`, and `--software` flags as `import capture`. Unlike a capture, where scaled renditions encode only while watched, every `--rendition` encodes from the start while the connection can fund it, so late viewers can fetch the recent past. With `--demand`, each one encodes only while watched.

`--metrics` writes one `start` line the moment the files start playing, which with `--demand` is once someone subscribes, so a benchmark following the file can time against it. `pts` is where the first picture and sample land on the broadcast's timeline, and `clock` is the wall-clock time of PTS zero, as in the `manifest` of [`play --metrics`](/bin/cli/play). Both are in microseconds, and `clock + pts` is the start in Unix time. A host whose wall clock is unset omits `clock`.

## Retention

- **`import --max-age`** (default `30s`): how long superseded groups stay fetchable for late joiners and HLS. Above `30s`, the publisher also caches them that long, memory permitting. Does not add playback latency.
- **`import --linger`** (default `30s`): keeps a cleanly finished broadcast announced after EOF so late subscribers can drain the tail (`0s` closes immediately; Ctrl-C ends cleanly without lingering). A gateway lingers after a clean end such as an RTMP unpublish, SRT end, or WHIP `DELETE`; a dropped connection closes the broadcast at once. `import rtsp`, `import archive`, `import capture`, and `import raw --loop` take no linger.
