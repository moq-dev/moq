# [L] Deliver MoQ Source video on the macOS GPU

## Goal

On macOS, the MoQ source presents VideoToolbox pictures to OBS on the GPU, without downloading them to CPU memory, and falls back to the CPU path the source already uses (moq-video's RGBA conversion into OBS's async video) when native presentation is unavailable. Stats show the actual decoder, the delivery path, and the fallback reason. Windows and Linux keep the CPU path.

## Plan

- Decode with `MoqVideoDecoderOutput.surface` set: each `MoqVideoDecodedFrame` retains the decoder's surface, `surface()` borrows it (`MoqVideoSurface::PixelBuffer` on macOS) for as long as the frame lives, and `pixels(format)` is the CPU fallback. A platform with no `MoqVideoSurface` variant refuses the opt-in. Hold the frame until OBS's GPU work reading it completes; held frames hold decoder pool slots.
- OBS's async video API takes only CPU frames, and a source type's output flags are fixed at registration, so GPU presentation needs the source (or a part of it) to render through `video_render`. Pick how that coexists with the async CPU fallback (a sync-rendered source on macOS only, a composite with a private async child for the fallback, or sync rendering everywhere) and record the choice here before building it.
- Import on the graphics thread: libobs imports an IOSurface only as BGRA or l10r on OpenGL and has no NV12 import on Metal, so convert VideoToolbox's NV12 to what OBS draws on the GPU. Preserve source timing (presentation timestamps and audio sync) instead of drawing the newest frame.
- Bound decoded frames retained by the render thread. On import failure, switch to the CPU path and show the reason in Stats. Keep fallback stable for the stream/device configuration rather than retrying every frame; re-probe on a relevant configuration change or restart. Device loss and resize must retire old surfaces only after rendering completes. Carry frame-generation identity so late callbacks cannot display frames from a replaced track.
- Stats need the decoder backend in use, which `MoqVideoConsumer` does not report yet; add it in moq-ffi for every binding.
- Validate with GPU copy/readback traces and p50/p95 decode-to-presentation delay. Exercise CPU fallback, GPU import failure, device loss, repeated start/stop, rendition change, and delayed terminal completion. Load the macOS artifact into the oldest supported OBS release and the current stable release.

## Hosts

- macos - the native VideoToolbox presentation path needs OBS and a GPU on macOS

## Related

- [VP8/VP9 in OBS](/quest/m3/obs-moq-video/vpx-obs.md) - restores the codecs the CPU path does not decode yet
