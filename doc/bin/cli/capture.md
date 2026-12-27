---
title: moq import capture
description: Capture and encode cameras, displays, windows, and audio natively
---

# moq import capture

Capturing devices requires the `capture` Cargo feature (plus `pipewire` on Linux for portal screen/window and per-app audio capture). Uses hardware encoders automatically, falling back to pure-Rust software H.264 (add `openh264` for a faster fallback), and encodes Opus audio on demand by default (`--audio <on|demand|off>`) and video continuously (`--video <on|demand|off>`):

```bash
moq --connect https://relay.example.com/anon --broadcast cam.hang import capture
moq ... import capture --display --system-audio
moq ... import capture --camera 0 --width 1280 --height 720 --fps 30 --bitrate 3000000 --codec h265
moq ... import capture --video demand --rendition sd=0.25 --no-thumbnail
```

Run `moq devices` to list camera, display, window, and app-audio IDs. Repeat `--rendition NAME=SCALE` for simulcast rungs encoded only when watched; `--bitrate`, `--audio-bitrate`, `--hardware`, and `--software` control encoding.
