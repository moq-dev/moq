---
title: moq play
description: Play a broadcast in a window or terminal, or into Y4M and WAV files
---

# moq play

Every default build plays in a terminal, without sound:

```bash
moq --connect https://relay.example.com/anon --broadcast my-stream.hang play --render terminal
moq ... play --render halfblock                # or kitty, instead of detecting Kitty graphics
```

A window and sound need the `play` Cargo feature:

```bash
moq --connect https://relay.example.com/anon --broadcast my-stream.hang play
moq ... play --delay 500ms                     # fixed playout buffer instead of auto
moq ... play --lookahead 30s                   # play faster-than-real-time bursts (e.g. TTS) from the start
moq ... play --decoder software                # skip the GPU; or pin one backend, e.g. kodecs-h264
moq ... play --render terminal                 # with sound; --audio off to mute
moq ... play --video off --metrics play.ndjson # audio only, logging speaker metrics every 250ms
```

`--decoder` is `auto` (hardware first), `hardware`, `software`, or a [backend](/lib/rs/moq-video) name such as `nvdec`, `vaapi`, `v4l2`, or `kodecs-h264` (use `--vaapi-device` or `--v4l2-decoder` to pin a Linux device). Software decodes H.264, plus VP8/VP9 when built with the `vpx` feature; H.265 and AV1 need hardware.

`--delay` defaults to `auto` (adaptive [jitter](/concept/audio-jitter) buffer, bounded with `--delay-min` and `--delay-max` up to 10s); `--stretch` defaults to `200ms` (set `0` to disable time-stretching); `--lookahead` defaults to `0`; keep it there for live streams, and see [Buffered playback](/lib/js/watch#buffered-playback) for what a burst needs to play from its start. Pass `--catalog-format <hang|msf>` to override catalog auto-detection, or `--echo <name>` (deprecated for 0.23.0) to publish viewer feedback. `moq play` follows announcements and publisher restarts automatically. Press `q`, `Esc`, or `Ctrl-C` to quit.

Every default build can also play into files, with no display or device:

```bash
moq ... play --output-video out.y4m --output-audio out.wav --metrics play.ndjson
moq ... play --output-audio out.wav --output-audio-channels mono    # stereo by default
```

Files are written at playout pace. A medium without a file is not played. `--metrics` writes a shared versioned NDJSON envelope with a `frame` line per picture and a final `summary` line (`schema.session`, `schema.media`, `schema.transport`). `schema.media` carries the renditions switched to, their codecs and decoders, while `schema.transport` carries the negotiated transport and peer's `peerImplementation` when it names one. Together they are enough to measure glass-to-glass latency and lip sync. Every timestamp and duration is a floating-point millisecond value: `wall` and `start` are Unix time, to compare across hosts, and `at` counts from `schema.session.startedMs` on a monotonic clock, to measure pacing. The summary's `schema.media.audio` block also totals what playout gave up: `underruns` that ran out of audio, `skips` that dropped `trimmed` of it, and how much `accelerated` playback removed to catch up. Silence filling a hole in the media can count in the last two.

Playback switches renditions with bandwidth, but a Y4M file holds one size: the largest rendition the catalog lists at the first picture that bandwidth may switch to (the selection flags and catalog `preference` narrow it), including one the publisher has disabled for now. Pictures of any other size are stretched to it, even from another aspect ratio, so compare a `frame` line's `width` and `height` with the Y4M header to tell a native picture from a scaled one. Capture one rendition alone with `--video-name`.

Playback ends once the broadcast's media ends. If an audio or video track is cut short, the other keeps playing and a later catalog update can restore the missing audio or video. The files keep what was decoded. `moq play` exits with an error if a failure remains when playback ends. A publisher that drops without finishing may come back, so `moq play` keeps waiting for it.
