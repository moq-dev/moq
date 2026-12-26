# [S] Preserve hardware capture PTS on macOS and PipeWire in moq-video

## Goal

Preserve hardware capture presentation timestamps mapped onto the host monotonic clock via `FrameChannel::push_at` across Apple (`avfoundation.rs`, `screencapture.rs`, `replaykit.rs`) and PipeWire (`pipewire.rs`) capture backends, removing dispatch-queue and main-loop callback jitter from captured frame timestamps without adding a clock-slew estimator.

Non-goals: adding a symmetric slew estimator to `FrameChannel::push_native`, or parsing V4L2 YUYV colorspace metadata (split into [capture-v4l2-yuyv-color.md](/quest/0.22.x/capture-v4l2-yuyv-color.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14158](https://github.com/moq-dev/moq/issues/14158)):
- ✅ **Drop the symmetric slew estimator:** WGC already uses `SystemRelativeTime` (`rs/moq-video/src/capture/wgc/native.rs:421`), V4L2 normally uses `CLOCK_MONOTONIC` (`rs/moq-video/src/capture/v4l2.rs:344-351`), and `moq-audio`'s `StreamClock` is not a symmetric slew estimator.
- ✅ **Preserve hardware capture PTS via existing `FrameChannel::push_at`:** map Apple `CMSampleBuffer` presentation timestamps (`avfoundation.rs`, `screencapture.rs`, `replaykit.rs`) and PipeWire `spa_meta_header::pts` (`pipewire.rs`, requesting header metadata) onto host `kio::clock::Instant`.

Verified state on `main`:
- `rs/moq-video/src/capture/channel.rs:121`: `FrameChannel::push_at(&self, surface: Surface, captured: Instant)` already exists and stamps `Frame` with `self.at(captured)` while preserving repeating-channel monotonic ordering (`hold` / `past`).
- `rs/moq-video/src/capture/avfoundation.rs:722`, `rs/moq-video/src/capture/screencapture.rs:497`, and `rs/moq-video/src/capture/replaykit.rs:184` all call `chan.push(...)`, stamping `Instant::now()` on callback execution instead of reading `CMSampleBuffer` presentation timestamps.
- `rs/moq-video/src/capture/pipewire.rs:1276,1314,1401` all call `chan.push(...)` and do not negotiate `SPA_PARAM_Meta` for `SPA_META_Header`.
- `rs/moq-video/src/capture/v4l2.rs:344-351` already forwards `meta.timestamp` into `pump::Read::FrameAt` -> `FrameChannel::push_native` (`rs/moq-video/src/capture/pump.rs:101`, `rs/moq-video/src/capture/channel.rs:135-180`), which anchors the first device timestamp to arrival and uses only differences, re-anchoring on stalls or step-backs.

Implementation guidance:
- **Apple backends (`rs/moq-video/src/capture/avfoundation.rs`, `screencapture.rs`, `replaykit.rs`)**:
  - Extract the `CMSampleBuffer` presentation timestamp (`CMSampleBufferGetPresentationTimeStamp` / `presentation_time_stamp`, which is on the host clock `CMClockGetHostTimeClock()` / `mach_absolute_time` for AVFoundation, ScreenCaptureKit, and ReplayKit).
  - Convert valid finite timestamps to `kio::clock::Instant` relative to current host time (falling back to `Instant::now()` when invalid/non-numeric or out of range) and call `chan.push_at(surface, captured)`.
- **PipeWire backend (`rs/moq-video/src/capture/pipewire.rs`)**:
  - Negotiate `SPA_META_Header` in `SPA_PARAM_Meta` during stream param setup.
  - Read `spa_meta_header::pts` (`CLOCK_MONOTONIC` nanoseconds when valid, i.e. not `SPA_PTS_INVALID` / negative), map it to `kio::clock::Instant` relative to `CLOCK_MONOTONIC` now, and pass it to `chan.push_at(...)` on all three frame push paths (`pipewire.rs:1276,1314,1401`), falling back to `Instant::now()` when absent or invalid.
- **Verification**:
  - Add unit tests for Apple `CMTime` -> `Instant` and PipeWire `spa_meta_header::pts` -> `Instant` conversion (including invalid/absent PTS fallback and 40 ms callback-jitter rejection through `FrameChannel::push_at`).
  - Run `just check` (and macOS cross-lint via `just ci`).

Public API: none. Wire: none.

## Closes

- [#14158](https://github.com/moq-dev/moq/issues/14158)

## Related

- [Parse V4L2 YUYV colorspace metadata in moq-video](/quest/0.22.x/capture-v4l2-yuyv-color.md) - sibling V4L2 YUYV colorspace quest split from #14158
