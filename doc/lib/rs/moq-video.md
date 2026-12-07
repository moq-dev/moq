---
title: moq-video
description: Native capture, hardware codecs, and GPU rendering
---

# moq-video

[![crates.io](https://img.shields.io/crates/v/moq-video)](https://crates.io/crates/moq-video)
[![docs.rs](https://docs.rs/moq-video/badge.svg)](https://docs.rs/moq-video)

What a browser gets from `getUserMedia` and WebCodecs, for native Rust: no
ffmpeg, no GStreamer, no system codec to install. `moq import capture` and
`moq play` are built on it.

| Module | Does | Backends |
| --- | --- | --- |
| `capture` | Camera, display, window, or application frames | AVFoundation + ScreenCaptureKit (macOS), AVFoundation + ReplayKit (iOS), V4L2 + X11/portal + PipeWire (Linux), Media Foundation + Windows.Graphics.Capture (Windows) |
| `encode` | Frames to H.264/H.265, published as a hang track | VideoToolbox, Media Foundation, NVENC, Vulkan Video, VAAPI, V4L2 M2M, MediaCodec (Android), openh264 |
| `decode` | A subscribed track back to frames | VideoToolbox, Media Foundation/DXVA, NVDEC, VAAPI, V4L2 M2M, MediaCodec (Android), openh264, libvpx |
| `render` | A frame as a `wgpu` texture | wgpu, with zero-copy Metal and Vulkan imports |

Selection is automatic and hardware first. GPU libraries are loaded at
runtime, so one binary starts anywhere and warns when it falls back to
software. openh264 is the H.264 fallback, behind the opt-in `openh264`
feature (vendored C++); the published bindings and binaries enable it. H.265 is
hardware-only, AV1 decodes through NVDEC and MediaCodec, and VP8 and VP9
decode in software through the opt-in `vpx` feature.

`encode::publish_capture` advertises the track up front and returns a
`Publication` that reports its status, plus the `Driver` that captures. Running
the driver keeps the camera open and encoding whether or not anyone subscribes,
so a late viewer can fetch the recent past. Set `encode::Capture::on_demand` to
open the camera only while someone subscribes, at the cost of that past. Either
way the driver first opens the camera once to learn its mode, which can raise a
permission prompt before anyone subscribes. A viewer who joins
once the current group's deltas outweigh twice its keyframe gets a fresh
keyframe, so `encode::Config::join` is only the longest a group runs. Through a moq-lite
relay, only the join that opens the relay's upstream subscription counts. A
build with the `v4l2` feature keeps every `Auto` or `Hardware` selection to its
GOP, whichever encoder it lands on, since a V4L2 driver may refuse the request.
Backends that can
change bitrate live follow the connection's send estimate while someone
watches, and return to the configured bitrate while nobody does.
`encode::Capture::renditions` adds smaller simulcast renditions, each an
`encode::Rendition` named `video/<name>` and scaled from the captured frame,
chained through `Options::lower` below the captured one and encoded only while
watched.

To publish frames from your own source, `encode::Producer` takes raw frames,
owns the encoder, and follows the same send estimate between frames, like
`moq_audio::encode::Producer`, once `Options::bandwidth` carries the
connection's allocator; the default holds the configured bitrate. Chain renditions through `Options::lower` for
simulcast: a higher rung stops encoding and advertises itself disabled while the
connection cannot fund it, then resumes on a keyframe. `encode::Publisher` is
the layer below, for frames you encoded yourself. Where the platform
allows it, frames stay on the GPU between capture, decode, encode, and render.

Opt-in features: `capture`, `pipewire` (Linux portal capture and PipeWire
cameras; links libpipewire), and `vpx` (links libvpx). `vaapi` (Intel and AMD on
Linux), `v4l2` (ARM SoC codecs such as a Raspberry Pi's), `nvidia`, and
`vulkan-video` are enabled by default. On Linux, with the `render` feature,
`render::export::Exporter` can use Vulkan Video to scale and encode H.264 or
H.265 on an AMD GPU with RADV.
The driver must expose both Vulkan Video encode extensions.

Every config that opens hardware (`encode::Config`, `decode::Config`,
`resize::Config`, `encode::Capture`) has a `device` field, on every platform
and feature set. `Device::Auto`, the default, lets each backend choose.
`Device::Render(path)` names a DRM render node: VA-API opens it, and NVENC and
NVDEC open the NVIDIA GPU behind it, so a host with several GPUs places each
codec on the one it names. `Device::Video(path)` names a V4L2 codec node. A
named node steers automatic backend selection to the backends that drive it,
and one that fails to open is an error rather than a search for another.
macOS, Windows, and Android pick their own device and ignore the field.
`capture::Config::cursor` is `Cursor::Drawn` (the default) or `Cursor::Hidden`.

On Wayland, the `pipewire` feature lets Rust callers request a screen or
window through the system picker with `capture::Source::Portal`. Keep the
selection for automatic reopens; create a new one to choose another source.
Restoring a grant without another dialog depends on compositor support. To
restore it in a later process too, watch `Selection::restore_token` and persist
each change, then seed the next run with `with_restore_token`. X11 continues
to select displays and windows by ID, and `capture::Source::Display`
refuses anything else rather than opening the picker.

On iOS, `capture::Source::Display` captures the app's own screen through
ReplayKit after a system prompt, and cameras capture through AVFoundation. Both
pause while the app is in the background and resume on return. As the phone
rotates, `encode::publish_capture` writes the turn that shows the camera
upright to the catalog's `rotation` (iOS 17 and later). Capturing the whole
device's screen needs a broadcast upload extension, which is not covered.

Windows display and window capture use Windows.Graphics.Capture on Windows 10
2004 or newer; application capture is not provided there. System and per-app
audio come from [`moq-audio`](/lib/rs/moq-audio).

A source picker lists with `capture::desktop()`: the displays, the windows with
where each sits on each display, and the apps that own them, each app with an
identity that survives a restart and an icon from `capture::icon`.
`capture::cameras()` says what kind each camera is where the system does.
`capture::Watch` follows either list as it changes, driven by system events,
except on macOS without the Accessibility permission, where it lists once a
second. A preview is an ordinary capture opened small and at one frame per
second, which measured 0.05% to 1.1% of a core per display in the
[configurations the crate lists](https://github.com/moq-dev/moq/blob/main/rs/moq-video/README.md#pictures).
On Wayland the system picker owns displays and windows, so listing them returns
`Error::Unsupported`; cameras still list and watch.

API: [docs.rs/moq-video](https://docs.rs/moq-video). Pair with
[`moq-audio`](/lib/rs/moq-audio).
