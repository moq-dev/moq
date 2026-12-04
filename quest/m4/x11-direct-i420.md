# [S] Convert common X11 capture pixel formats directly to I420

## Goal

`rs/moq-video/src/capture/x11.rs` converts standard 32-bit BGRx/BGRA/RGBx/RGBA X11 frames directly to I420 (reusing `I420::from_bgra` / `I420::from_rgba`) instead of unpacking every pixel into an intermediate RGB buffer, verified with before/after `measure_capture` / `x11_rgb_workload` measurements.

Non-goals: breaking public `moq-video` capture APIs or removing the generic `PixelFormat::rgb` fallback for uncommon TrueColor layouts.

## Plan

Tracked in [moq-dev/moq#10266](https://github.com/moq-dev/moq/issues/10266).

Today `rs/moq-video/src/capture/x11.rs` unpacks every pixel into `self.rgb` and then runs `I420::from_rgb` (~12 to 14 ms/frame on ARM64 1080p), while `I420::from_bgra` (`rs/moq-video/src/frame.rs`) already exists behind `#[cfg(all(target_os = "linux", feature = "pipewire"))]`.

Steps:
- Widen `I420::from_bgra`'s `cfg` to cover `capture` as well as `pipewire`.
- Match exact BGRx/BGRA/RGBx/RGBA masks, byte order, and stride in `rs/moq-video/src/capture/x11.rs` to convert directly to I420, keeping `PixelFormat::rgb` as fallback for exotic layouts and cursor-composited paths (unless measured).
- Record before/after numbers from `measure_capture` and `x11_rgb_workload` plus unit tests verifying pixel-exact parity with the generic path.

Public API: none. Wire: none.

## Closes

- [#10266](https://github.com/moq-dev/moq/issues/10266)
