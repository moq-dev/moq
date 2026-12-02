# [M] moq-video's Apple encode and decode Sinks run on their own thread

## Goal

On macOS and iOS, both `moq_video::decode::Sink` and `moq_video::encode::Sink` run on their own worker thread (like other platforms) so VideoToolbox decode, NV12 CPU download, and encode/resize never block the binding's host executor or tokio workers, verified by multi-1080p60 measurement.

Non-goals: public API or wire changes.

## Plan

Follow-up of [moq-dev/moq#7375](https://github.com/moq-dev/moq/pull/7375) (encode) and [moq-dev/moq#10319](https://github.com/moq-dev/moq/pull/10319) / [moq-dev/moq#10335](https://github.com/moq-dev/moq/issues/10335) (OBS MoQ Source on macOS hitting C++ host-executor starvation under multiple 1080p60 VideoToolbox decodes).

Both `rs/moq-video/src/encode/sink.rs:17-20` and `rs/moq-video/src/decode/sink.rs:13-15` keep `#[cfg(apple)] mod inline` with stale comments claiming `CVPixelBuffer` is `!Send`; `rs/moq-video/src/frame.rs:1653-1654` already implements `unsafe impl Send + Sync for apple::PixelBuffer`.

Decided 2026-10-30 (maintainer, follow-up planning after `/quest-afk`): give Apple the same threaded encode `Sink` as the other backends and delete the inline path and stale comment.

Decided 2026-12-02 (maintainer, `/quest-import` pre-`0.22.0` triage):
- ✅ Promote this quest from `m5` to `m3` (named consumer: OBS MoQ Source on macOS) and widen it to cover both `moq_video::decode::Sink` and `moq_video::encode::Sink` (rejected: keeping encode in `m5` with a separate decode quest).
- ✅ Use `threaded::Inner` on Apple for both CPU and native `PixelBuffer` output, deleting both `#[cfg(apple)] mod inline` paths completely (rejected: CPU-only threaded sink keeping `mod inline` for native `PixelBuffer`).

Verification on a macOS host:
- Measure before and after: per-picture time spent on the host executor thread for one and several 1080p60 VideoToolbox decoders (both native `PixelBuffer` and CPU NV12 download) against the threaded sink.
- Run `moq-video` encode and decode tests (including a forced-CPU transcode ladder) and confirm tokio/host executor workers stay free.

Public API: none. Wire: none.

## Hosts

- macos - requires a macOS host with VideoToolbox to verify and measure

## Closes

- [#10335](https://github.com/moq-dev/moq/issues/10335)
