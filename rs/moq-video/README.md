[![Documentation](https://docs.rs/moq-video/badge.svg)](https://docs.rs/moq-video)
[![Crates.io](https://img.shields.io/crates/v/moq-video.svg)](https://crates.io/crates/moq-video)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT)

# moq-video

Native video capture, encoding, decoding, and publishing for
[Media over QUIC](https://github.com/moq-dev/moq). Guide: [doc.moq.dev/lib/rs/moq-video](https://doc.moq.dev/lib/rs/moq-video).

The video counterpart to [`moq-audio`](https://crates.io/crates/moq-audio).
Everything is native per-platform code with no ffmpeg dependency: capture, color
conversion, and the codec backends are all in-tree or thin wrappers over system
frameworks / vendored static libs. The public API is codec-agnostic, so no
signature, type, or error variant names a backend or a capture implementation;
swapping or bumping a backend crate is not a breaking change.

## Capture

Enable `capture-camera` for cameras or `capture-screen` for displays, windows
and apps. Use `cargo add moq-video --features capture` for both. Either feature
exposes the same capture API. Listing or opening a disabled source returns
`Error::Unsupported`. The default source is a camera, so screen-only callers
must set `capture::Config::source`. The default build omits capture entirely.

Per-platform, picked at compile time:

- **macOS**: AVFoundation (camera) and ScreenCaptureKit (display, window, or
  application), yielding zero-copy `CVPixelBuffer` surfaces straight to
  VideoToolbox.
- **iOS**: AVFoundation (camera) and ReplayKit (this app's own screen, the
  default `capture::Source::Display`), the same zero-copy surfaces. Capture
  pauses while the app is in the background and resumes on return, but a call
  or lock that stops ReplayKit ends the screen capture with its error; start it
  again to resume. A camera
  reports the turn that shows it upright as the phone rotates (iOS 17 and
  later), which `encode::publish_capture` writes to the catalog's `rotation`.
  A requested size picks the nearest camera session preset. The screen keeps
  its own size. The app's Info.plist needs `NSCameraUsageDescription` to open
  a camera. The whole device's screen, through a broadcast upload extension,
  is not covered.
- **Linux**: native V4L2 (camera; YUYV resampled, MJPEG via `zune-jpeg`) and
  native X11 monitor/window selection and capture, plus xdg-desktop-portal +
  PipeWire for a picker-chosen screen or window (`capture::Source::Portal`,
  behind the `pipewire` feature). `capture::Source::Display` is X11-only and
  refuses a Wayland display rather than opening the picker. A portal selection
  keeps its restore token, so its publication's demand-driven reopens don't
  re-prompt. `capture::Source::PortalSession` captures a stream on a session the
  caller already started, such as a RemoteDesktop one, without another prompt.
- **Windows**: native Media Foundation (camera; `IMFSourceReader`) and
  Windows.Graphics.Capture (display and window; Windows 10 2004/build 19041
  or newer). Screen capture honors `Config::cursor` and converts BGRA to an
  owned NV12 texture on the GPU, shared with the Media Foundation encoder;
  software encoding downloads that texture. Odd screen edges are cropped to
  even dimensions. Builds before 19041 return `Error::Unsupported`, with no
  older capture fallback. The system capture border remains unless borderless
  access is available (build 20348+) and granted.

`capture::cameras()` lists AVFoundation, V4L2, or Media Foundation cameras with
identifiers accepted by `capture::Source::Camera`, and each camera's
`CameraKind` (built in, external, phone, or virtual) where the
system says. With the `pipewire` feature,
a Linux webcam that PipeWire fronts lists as `pipewire:<node name>` rather than
`/dev/videoN`, because PipeWire lets several clients share it, and the default
camera is PipeWire's when it lists one, else `/dev/video0`.

`capture::desktop()` lists what a picker shows in one call on macOS, Windows,
and X11: the displays, the windows, and the apps that own them. Each app has an
identity that survives a restart (the bundle identifier on macOS, the
application user model id or executable path on Windows, the `WM_CLASS` class
on X11) and a name, and `capture::icon(app, size)` fetches its icon as RGBA
pixels. Each window carries a placement per display it shows on, in that
display's pixels. Display ids name a display for as long as it stays connected,
and across reconnects where the system can tell it apart: its display UUID on
macOS, its graphics adapter's device path and connector (target id) on Windows,
which hold while the monitor sleeps and across reboots, and
`x11:<RandR monitor name>` on X11.

`capture::Watch::desktop` and `capture::Watch::cameras` follow those lists,
waking with the whole list on each change and keeping each item's id while it
stays listed. Windows and X11 hear of every change from the system; on macOS,
`WindowEvents::Accessibility` does too when the process holds that permission,
and `WindowEvents::Relist` lists once a second instead.

On a Wayland session, `capture::desktop()`, `capture::icon`, and
`capture::Watch::desktop` return `Error::Unsupported`, even with XWayland
running: the desktop portal picker owns displays and windows there and exposes
no stable identifier, so ask it with `capture::Source::Portal`. Cameras list and
watch as they do elsewhere.

### Pictures

For a picker, set `Config::width` and `Config::height` to the thumbnail bounds,
`Config::framerate` to one frame per second, and `Config::output` to `Output::Cpu`.
Display and window captures fit inside those bounds at their original aspect
ratio and never enlarge a source.

For a camera, also set `Config::preview = true`. The stream fits each frame
inside the bounds at its original aspect ratio, rounding down to even pixels.
It never enlarges a frame. You can specify just one dimension. The frame rate
limits delivery even when PipeWire shares a faster camera with another client.
By default, cameras deliver the mode chosen by the backend.

We measured the following CPU use in-process for one display at one frame per second.

| Desktop | Display | Picture | CPU |
|---|---|---|---|
| macOS (ScreenCaptureKit scales it) | 1920x1080 | 320x180 | 0.05% of a core |
| Windows (debug build) | 2560x1440 | 320x180 | 0.57% of a core |
| X11 (server's copy not counted; release build) | 1920x1080 | 320x180 | 1.1% of a core |

Embedded applications can consume raw capture without creating a MoQ
broadcast:

```rust
let mut config = moq_video::capture::Config::default();
config.source = moq_video::capture::Source::Display(moq_video::capture::DisplaySelection::default());

let mut capture = moq_video::capture::open(&config).await?;
while let Some(frame) = capture.read().await? {
    // Encode, render, or inspect the newest captured frame; `frame.surface`
    // holds the pixels and `frame.timestamp` the capture time.
}
```

On macOS, set `DisplaySelection::exclude_self` to leave this process's windows out
of a display capture, including those it opens later. Elsewhere, opening it fails
with `Error::Unsupported`.

On Wayland, set `Source::Portal(portal::Selection::new(portal::Kind::Screen))`
instead and keep that selection for the publication's reopens.

To capture the screen a RemoteDesktop session controls, start its screencast
yourself and pass the stream the portal returned as `Source::PortalSession`. The
session stays yours to close; `capture::portal::Session` has an example.

A viewer can draw the mouse cursor itself, so it moves without waiting for a
frame. `Cursor::Separate` leaves it out of the frames and reports it beside them:

```rust
config.cursor = moq_video::capture::Cursor::Separate;

let capture = moq_video::capture::open(&config).await?;
let mut cursor = capture.cursor().expect("a separate cursor");
while let Some(state) = cursor.next().await {
    // `None` while the pointer is hidden or outside the capture.
    let Some(pointer) = state.pointer else { continue };
    // Send `pointer.shape` once per `id()`, and `pointer.position` every time.
}
```

| System | How the cursor is followed | What it misses |
|---|---|---|
| Windows | Sampled every 8 ms. | Pixels that invert the screen, as in the text cursor, turn black with a white outline. A pointer enlarged in the accessibility settings has softer edges. |
| macOS | Sampled every 8 ms. | Apple plans to remove the API that names other applications' cursors. The capture then fails to open. |
| X11 | Shapes by event, position every 8 ms. | A cursor that an application hides through XFixes is still reported. |
| Wayland | Metadata on the portal's stream. | Moves arrive no faster than the capture's frame rate. |

Elsewhere, opening it fails with `Error::Unsupported` and the reason: XWayland,
an X server without XFixes, and a portal without the metadata cursor mode, such
as wlroots'.

The stream retains only the newest unconsumed frame, so a slow encoder adds
drops rather than latency. `read` ends with `None` when the source stopped for
a benign reason, such as a window resize, so reopen to follow it. Permission
denial and a source disappearing are terminal, reported as
`Error::PermissionDenied` and `Error::SourceUnavailable`.
On Windows, opening a minimized or hidden window returns `Error::SourceUnavailable`,
as does one that becomes so before its first frame. After capture starts,
receiving no usable first frame within five seconds also returns
`Error::SourceUnavailable` and releases the capture session.
An established capture pauses while the window is minimized or hidden, and
fails with `Error::SourceUnavailable` once the window is destroyed. Unchanged
Windows content repeats the last owned GPU texture every 250 ms (or every frame
interval, if longer), with advancing presentation timestamps, so a static share
remains live.

On a Windows desktop, `just rs wgc` runs the opt-in WGC hardware exercises.
They capture each monitor and their own test windows: cursor on and off, an
odd-sized window, SD/HD color through Media Foundation and openh264 to decoded
pixels, resize, close, minimize (including during startup), still-window
pacing, and a separate cursor against a drawn one. They open windows and move
the mouse, so leave the desktop alone while they run. They require a GPU video processor and a hardware H.264 encoder;
unsupported hardware fails rather than silently skipping the exercise.
Multi-monitor and hybrid-GPU machines and the Windows 10 border still need a
manual run. The conversion workload prints submission time and batch completion
time including one final readback, not end-to-end latency.

`just rs macos-cursor` compares a separate cursor against a drawn one on an
unlocked Mac whose terminal may record the screen, and `just rs x11-cursor` does
so on a virtual X server. The first moves the mouse.
`just rs macos-exclude-self` checks on such a Mac that a display capture leaves
out this process's windows.

## Encode

The codec is chosen via `encode::Codec`. Backends are tried in order (hardware
first, then software) and the first that opens wins; `encode::Backend` narrows the
choice (`Auto` / `Hardware` / `Software` / a named backend).

| Codec | Software | macOS | Windows | Linux | Android |
|---|---|---|---|---|---|
| H.264 | OpenH264 (feature `openh264`), kodecs-h264 (feature `kodecs-h264-encode`) | VideoToolbox | Media Foundation | NVENC (feature `nvidia`), VAAPI (feature `vaapi`), V4L2 (feature `v4l2`), Vulkan Video (feature `vulkan-video`, external Vulkan images only) | MediaCodec (feature `mediacodec`, API 26+) |
| H.265 | none | VideoToolbox | Media Foundation | NVENC (feature `nvidia`), VAAPI (feature `vaapi`), V4L2 (feature `v4l2`, NVIDIA Jetson), Vulkan Video (feature `vulkan-video`, external Vulkan images only) | MediaCodec (feature `mediacodec`, API 26+) |
| AV1 | none | none | none | VAAPI (feature `vaapi`), V4L2 (feature `v4l2`, NVIDIA Jetson Orin with NVENC) | none |

Every backend emits Annex-B with in-band parameter sets (SPS/PPS, plus VPS for
H.265), or AV1 OBUs with a sequence header on every keyframe, so the matching
`moq_mux::codec` importer handles framing and catalog registration directly.
There is no software H.265 or AV1 encoder (they're hardware-only).

A hardware encoder may refuse a small picture: H.265 under Mesa on RDNA4 has a
minimum of 384x128. `Auto` moves on to the next encoder, and when none is left
VA-API's minimum comes back in `Error::BelowMinimum`.

AV1 needs a GPU that encodes it (Intel Arc or Meteor Lake and later, AMD RDNA3
and later, Jetson Orin NX or AGX Orin) and fails with `Error::NoEncoder` elsewhere. AV1
cannot crop, so the size must be a multiple of the driver's alignment: under
Mesa, 8x2 on RDNA4 and 64x16 on RDNA3. On VA-API with `Config::resize` set, as capture and
`moq-transcode` do, the encoder scales to the nearest size below that fits
(1920x1072 for 1080p on RDNA3); otherwise it refuses. One tile limits it to
4096x2304. A Jetson refuses full-range input for AV1, which it cannot label.

`encode::Encoder::encode` takes a raw `Frame` (a timestamp plus a `Surface`
holding the pixels) and returns `encode::Encoded`s: one whole access unit each,
carrying the timestamp of the picture it was encoded from and whether it is a
keyframe, forced by `cut()` or on the join cadence. The timestamp matters for a
backend that buffers, which hands back an earlier frame's access unit while a
later one goes in, and for the tail `finish()` drains. Feed frames from capture or `decode`, or use
`Surface::rgba` for tightly packed RGBA. For padded rows or explicit color,
wrap the result of `I420::from_rgb`, `I420::from_rgba`, or `I420::from_bgra` in
`Surface::I420`. Set `Config::color` to `Some(color)` before opening the encoder
if the chosen color differs from `Color::infer` for the encoder size.

Group boundaries are automatic: `Config::join` is the time between join points
(a keyframe every two seconds by default, rounded to whole frames, and a join of
zero is refused at open), so an application never has to think about them. It
is measured by the frames' timestamps, so a source running slower than
`Config::framerate` still keys every join.
`Encoder::cut()` opens a group at the next frame when something outside the
encoder needs a decodable starting point there: a source group boundary, a scene
change, a source switch. The request is held until a frame
arrives, so it is safe to call before you have one. It fails with
`Error::CutUnsupported` on a backend that cannot force a boundary (a V4L2
driver without the force-keyframe control), and queues nothing then: groups
keep falling every `Config::join`'s worth of frames at `Config::framerate`. `encode::Sink` answers the same
way, awaited.

Public entry points:

- `encode::publish_capture(...)` captures a webcam, encodes it, and publishes it,
  returning a `Publication` that reports its state and the `Driver` to run:
  the track and catalog are advertised up front. By default, the camera opens
  only while a subscriber is watching and is released when the last one leaves.
  Set `Capture::on_demand` to `false` to keep it open whether or not anyone is
  watching.
- `encode::Producer` encodes raw frames you supply and publishes them
  (`write(frame)`), registering the catalog rendition up front. Given the
  connection's bandwidth allocator, it retunes the encoder to its grant between
  frames; given the next lower rendition as `Options::lower`, it is a simulcast
  rung that stops encoding while the grant cannot fund it and resumes on a
  keyframe. While nobody watches, it closes its encoder unless
  `Options::retain` keeps it encoding, which a rung does only while its grant
  funds it. `finish()` drains the encoder and returns an optional `Hold` for a
  track the catalog did not retain.
- `encode::Publisher` publishes frames you encoded yourself (`publish(&Encoded)`),
  handling the catalog and framing. Each is published at its own timestamp.

The default feature set is empty. Enable `mediacodec`, `nvidia`, `v4l2`, or
`vaapi` explicitly for the hardware backends your build uses. Enable
`vulkan-video` for Vulkan Video encoding of external images on Linux.
Every build includes the pure-Rust `kodecs-h264` software H.264 decoder.
Software H.264 encoding is opt-in: `openh264` selects the faster vendored C++
OpenH264 encoder (enable it wherever a GPU-less host is expected), and
`kodecs-h264-encode` enables the slower pure-Rust `kodecs-h264` encoder (which
warns when it encodes slower than real time). `nvidia` and `vaapi` are
Linux-only, `dlopen` their drivers at runtime, and need no build-time toolkit
(`kodecs-vaapi` checks its libva bindings in). `v4l2` is Linux-only and needs
no build-time toolkit, since `kodecs-v4l` checks its bindings in. It also drives
an NVIDIA Jetson's codecs, by loading the `libnvv4l2` that ships with the board
at runtime. It refuses to open where the board's own device nodes do not
(`/dev/nvmap`, a `/dev/dri` render node and, to decode, the GPU's), as in a
container that was not given them. Automatic selection also codes one picture
on a Jetson's engine first, once per process, and moves on if none comes back;
naming `v4l2` skips that test. `vpx` is opt-in because
libvpx comes from the build host through pkg-config (set `VPX_STATIC=1` to link
the archive, as the Nix dev shell does). `render` is also opt-in so codec-only
consumers do not compile wgpu. It compiles one wgpu backend: Metal on Apple
platforms, DX12 on Windows, and Vulkan elsewhere. To draw through another, such
as GL on a machine without a Vulkan driver, enable that feature on your own
`wgpu` dependency (`cargo add wgpu@31 --no-default-features --features gles`).
With its default features on, `wgpu` compiles every backend.

### External Vulkan producers

External Linux Vulkan producers construct `frame::vulkan::Slot` from exported
memory and timeline FDs, an `Image` describing the exact Vulkan allocation,
and a guard retaining the producer's allocation. The unsafe constructor
requires the original allocation size, memory type for opaque FDs, and
matching image creation parameters. Before signalling ready, release ownership
to `VK_QUEUE_FAMILY_EXTERNAL` in `GENERAL` layout. Acquire it back in the same
layout after completion and before reusing the image. The wgpu exporter handles
this for its own slots.

Set `encode::Config::input` to the image's device before opening or probing the
encoder. `Backend::Auto` selects an importing backend on that device and refuses
unsupported devices without a CPU fallback. Feed each published image through
`Surface::Vulkan`. NVENC imports it into CUDA and shares one full-size NV12
conversion per capture and color space. With `vulkan-video`, Vulkan Video imports opaque FDs on
RADV and converts and scales on the GPU for H.264 and H.265. Pin `Config::color`
when renditions cross the SD/HD color-inference boundary.

`Slot::publish` consumes the producer slot and `Completion::wait` returns it
only after the last reader finishes its GPU work. Publish only what you will
encode: an unconsumed or failed frame fails completion and loses its slot for
good, since nothing signalled its timeline, so drop excess captures before
publishing. Non-exportable application images need a GPU copy into an exportable
slot. External Vulkan images have no CPU mapping or download fallback.

### Capacity and health

On Linux, `gpu::Monitor::new(&device)` watches the GPU a `frame::vulkan::Device`
names, and `monitor.snapshot()`, called about once a second, reports what deciding
on one more encode or decode needs: the codec sessions this crate holds open and
the memory it may still allocate under `process`, and the model, health, sessions,
memory, and video engine load across every process under `device`. The caller
writes no vendor code. A value the driver does not report is `None`: only NVIDIA
counts every process's encoders, and of Intel's drivers only `i915` reports engine
load, to a process with `CAP_PERFMON` or where `kernel.perf_event_paranoid` is 0 or
less. The `gpu` module's docs list which driver reports what.

Run `just rs gpu` for the opt-in hardware tests. On NVIDIA, they check CUDA
imports, slot reuse, and NVENC renditions. On AMD with both Vulkan Video encode
extensions, they decode two renditions of each codec and check that wgpu
selects Vulkan Video.

## Decode

`decode::Consumer` (the mirror of `moq_audio::decode::Consumer`) subscribes to an
H.264, H.265, AV1, VP8, or VP9 track and returns raw `Frame`s. A hardware-decoded frame stays
on the GPU: feeding it back to a compatible hardware `encode::Encoder` on the
same device keeps it there (the transcode path), while `into_i420()` downloads
it. An encoder that can't take that surface (openh264, or a different device)
downloads it through I420 for you. Every frame carries a `Surface`, a
`#[non_exhaustive]` enum naming where the pixels live (`PixelBuffer` on macOS and iOS,
`Texture` on Windows, `Vulkan` and `Cuda` on Linux, `HardwareBuffer` on Android,
or CPU `I420`). Match
it to take a GPU path for a representation you recognize, and fall back to
`Surface::into_i420()` for readback-capable surfaces. GPU-only
`Surface::Vulkan` refuses CPU conversion. A CUDA consumer copies a `Surface::Cuda`
frame into its own device memory with `copy_to_device`. On macOS `Surface::into_pixel_buffer()`
is the mirror: free for a hardware-decoded frame, an upload for a CPU one.
`Surface::into_i420()` returns typed pixels with size and color intact;
`I420::into_data()` explicitly extracts the packed bytes. `Surface::to_rgba(config)`
is the portable exit for CPU image and UI toolkits, returning owned, tightly
packed pixels with the surface's color metadata applied. It borrows the surface,
so a frame held behind an `Arc` shared with something else converts without
being unwrapped first.
Backends are tried hardware-first, like encode:

| Codec | Software | macOS | Windows | Linux | Android |
|---|---|---|---|---|---|
| H.264 | kodecs-h264 | VideoToolbox | Media Foundation (DXVA) | NVDEC (feature `nvidia`), VAAPI (feature `vaapi`), V4L2 (feature `v4l2`) | MediaCodec (feature `mediacodec`, API 26+) |
| H.265 | none | VideoToolbox | Media Foundation (DXVA) | NVDEC (feature `nvidia`), VAAPI (feature `vaapi`), V4L2 (feature `v4l2`, on an NVIDIA Jetson) | MediaCodec (feature `mediacodec`, API 26+) |
| AV1 | none | none | none | NVDEC (feature `nvidia`), V4L2 (feature `v4l2`, on an NVIDIA Jetson) | MediaCodec (feature `mediacodec`, when the device provides it) |
| VP8, VP9 | libvpx (feature `vpx`) | none | none | none | none |

On macOS and iOS VideoToolbox decodes H.264 and H.265 on hardware, pulling the parameter
sets (SPS/PPS, plus VPS for H.265) out of each keyframe to build the format
description. On Windows the Microsoft decoder MFT runs synchronously with a
Direct3D11 device bound to it, so the decode happens on the GPU through DXVA
(NVDEC / Intel / AMD). H.264 falls back to software on a GPU-less host; H.265 has
no software decoder, so it needs the GPU path (on Windows, an HEVC decoder MFT:
the inbox HEVC Video Extensions or a vendor one). On Linux, NVDEC decodes H.264,
H.265, and 8-bit 4:2:0 AV1 to CUDA NV12 frames. VA-API encodes AV1 but does not
decode it. VA-API decodes H.264 and H.265
to DMA-BUF surfaces the renderer imports without a download. It accepts H.265
Main and Main 10 with 8-bit 4:2:0 samples and rejects 10-bit samples.
A Jetson decodes H.264, H.265, and AV1 to NVMM surfaces its own encoder takes,
and also rejects 10-bit samples.
libvpx decodes VP8 and VP9
profile 0 to CPU I420 on every platform; other VP9 profiles (4:4:4, 10-bit) are
refused rather than narrowed to 8-bit 4:2:0. Any other rendition yields
`Error::UnsupportedCodec`.

`decode::Config::output` says where decoded pictures live: `Output::Native`
(the default) hands back whatever the backend decoded into, a GPU surface or
CPU pixels, `Output::Cpu` delivers every picture as `Surface::I420`,
decoded straight to system memory where the backend can and downloaded where it
cannot, and `Output::Render` keeps only the surfaces `render::Renderer` imports
and downloads the rest. The renderer refuses any other GPU surface, so a player
decodes with `render::output(&device)`, which picks `Output::Render` for a
device that can import and `Output::Cpu` for one that cannot (wgpu's GL
backend, or Linux without DMA-BUF import). `capture::Config::output` makes the same choice
for captured frames. An application drawing several videos in one pass shares a
`render::Importer`, which hands back each frame's planes as textures to sample
itself. `decode::Config::scale_hint` asks a decoder with a hardware scaler
(NVDEC) to emit that size; it is a hint, so check `Frame::size` and use
`Frame::resize` for the exact size. `decode::Consumer` takes `decode::Options`,
which pairs that config with the subscription's `start` and `delay`: the
`min` floors the playout target and `max` limits how far behind live a stalled
group may fall. A `Start::Latest` join reaches back by the target, initially
100 ms or the floor if higher. Read the target with `Consumer::delay()`, or
set `estimate = false` to hold `min` exactly (zero if omitted). A minimum
above the track's maximum age is refused. The subscription's
`priority` (hang's video priority by default) orders the track against others on
the session under congestion, and `decode::Consumer::set_priority` moves it in place.
`decode::Consumer::arrival` reports when the access unit behind the latest picture
arrived, even when the decoder reordered or held it back, so a player can feed a
playout clock or split latency into network and decode time.

Common feature sets:

```bash
cargo add moq-video                                      # platform codecs on Apple/Windows, software H.264 decode elsewhere
cargo add moq-video --features nvidia,vaapi              # add selected Linux hardware backends
cargo add moq-video --features openh264                  # add the faster OpenH264 software encoder
cargo add moq-video --features nvidia                    # Linux NVIDIA only
cargo add moq-video --features render                    # add the wgpu renderer
```
