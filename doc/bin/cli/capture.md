---
title: moq import capture
description: Capture and encode cameras, displays, windows, and audio natively
---

# moq import capture

Capturing devices requires the `capture` Cargo feature (on Linux, add `pipewire` for portal screen/window and per-app audio capture, or `pulseaudio` for PulseAudio). Uses hardware encoders automatically, falling back to pure-Rust software H.264 (add `openh264` for a faster fallback), and encodes Opus audio on demand by default (`--audio <on|demand|off>`) and video continuously (`--video <on|demand|off>`):

```bash
moq --connect https://relay.example.com/anon --broadcast cam.hang import capture
moq ... import capture --display --system-audio --no-cursor
moq ... import capture --camera 0 --width 1280 --height 720 --fps 30 --bitrate 3000000 --codec h265
moq ... import capture --video demand --rendition sd=0.25 --no-thumbnail
```

Run `moq devices` to list camera, display, window, and app-audio IDs. Pick sources with `--camera [id]`, `--display [id]` (alias `--screen`), `--window <id>`, `--app <id>` (macOS), `--microphone [id]`, `--system-audio`, or `--app-audio <id>`. Repeat `--rendition NAME=SCALE` for simulcast rungs encoded only when watched; `--bitrate`, `--audio-bitrate`, `--hardware`, `--software`, `--vaapi-device`, and `--v4l2-encoder` control encoding.
