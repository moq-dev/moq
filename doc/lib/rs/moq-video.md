---
title: moq-video
description: Native camera/screen capture, hardware codecs, and GPU rendering in Rust
---

# moq-video

[![crates.io](https://img.shields.io/crates/v/moq-video)](https://crates.io/crates/moq-video)
[![docs.rs](https://docs.rs/moq-video/badge.svg)](https://docs.rs/moq-video)

Native Rust equivalent of `getUserMedia` + WebCodecs + GPU rendering, with no FFmpeg or GStreamer required. Powers `moq import capture` and `moq play`.

| Module | Role | Backends |
| --- | --- | --- |
| `capture` | Camera, display, window, or app capture (apps on macOS only, the app's own screen on iOS) | AVFoundation + ScreenCaptureKit (macOS), AVFoundation + ReplayKit (iOS), V4L2 + X11/Portal/PipeWire (Linux), Media Foundation + Windows.Graphics.Capture (Windows) |
| `encode` | Raw frames to H.264/H.265/AV1 tracks | VideoToolbox, Media Foundation, NVENC, Vulkan Video, VA-API (the only AV1 encoder), V4L2 M2M (including NVIDIA Jetson), MediaCodec (Android), OpenH264 (`openh264`) or kodecs-h264 (`kodecs-h264-encode`) |
| `decode` | Subscribed H.264/H.265/AV1 (plus VP8/VP9 via `vpx`) tracks back to frames | VideoToolbox, Media Foundation/DXVA, NVDEC, VA-API, V4L2 M2M (including NVIDIA Jetson), MediaCodec (Android), kodecs-h264 (software H.264, always built in), libvpx (`vpx` for VP8/VP9) |
| `render` | Zero-copy `wgpu` texture rendering | Metal, Vulkan, DX12 |
| `thumbnail` & `convert` | Periodic JPEG/PNG preview generation and pixel-format conversion | Pure Rust |
| `gpu` | One GPU's sessions, memory, load, and health, for deciding whether another encode or decode fits (Linux only) | NVIDIA, AMD, Intel; a value the driver does not report is `None` |

- **Hardware first, loaded dynamically**: selects GPU codecs automatically at runtime and keeps frames GPU-resident across capture, encode, decode, and render where supported. Pin a specific Linux GPU via `Device::Render("/dev/dri/renderD128".into())`.
- **Cursor beside the frames**: `capture::Cursor::Separate` leaves the mouse cursor out of a screen capture and reports its shape and position through `Stream::cursor`, so a viewer draws the pointer without waiting for a frame. Windows, macOS, X11, and GNOME or KDE on Wayland; elsewhere `capture::open` fails with the reason.
- **Adaptive bitrate & simulcast**: `encode::publish_capture` and `encode::Producer` follow the connection's send estimate once you set `Capture::encode.bandwidth` or `Options::bandwidth` to its allocator (the default holds the configured bitrate); chain simulcast rungs via `Options::lower` (higher rungs pause cleanly under congestion). `Producer::write` drops frames and closes the encoder while nobody watches, so wait for `demand` before writing a finite clip; `Options::retain` keeps a rendition encoding so late viewers can fetch the recent past, though a simulcast rung still pauses while its share can't fund it. Captures are on demand by default. Set `Capture::on_demand` to `false` to keep the camera open and capture continuously. The initial open still learns the mode and can raise the permission prompt.
- **Cargo features**: The default feature set is empty, while pure-Rust H.264 decoding is always enabled. Opt into `mediacodec`, `nvidia`, `v4l2`, or `vaapi` for hardware backends, then select `capture-camera`, `capture-screen`, both via `capture`, `pipewire` (Linux Wayland portals & PipeWire cameras), `openh264` (faster software H.264 encode), `kodecs-h264-encode` (slower pure-Rust software H.264 encode), `vpx` (software VP8/VP9), `render`, and `vulkan-video` as needed.

The capture listing API provides `capture::desktop()` for displays, windows, and owning apps, plus `capture::icon()` for app pixels. `capture::Watch` follows desktop and camera changes. On Wayland, desktop listing is unsupported because the system picker owns those sources. Preview pictures use a small ordinary capture at one frame per second.

Pair with [`moq-audio`](/lib/rs/moq-audio). API: [docs.rs/moq-video](https://docs.rs/moq-video).
