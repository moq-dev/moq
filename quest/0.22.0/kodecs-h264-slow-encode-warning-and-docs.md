# [XS] Warn once when kodecs-h264 encode falls behind real time and update docs

## Goal

Keep `kodecs-h264` enabled by default as the pure-Rust H.264 software fallback, warn once per encoder instance when measured encode time exceeds the frame interval (naming the remedies: a smaller size, a hardware encoder, or the `openh264` feature), and update stale CLI and `moq-video` docs that still state software H.264 requires `openh264`.

Non-goals: making `kodecs-h264` opt-in by name, refusing encodes by an arbitrary resolution cutoff, or optimizing `kodecs-h264` encoder throughput (tracked upstream in `moq-dev/kodecs` `m1/kodecs-h264/encoder/{kernels,row-threads}.md`).

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` of [moq-dev/moq#12824](https://github.com/moq-dev/moq/issues/12824)):
- ✅ Keep `kodecs-h264` enabled by default in `SOFTWARE` (`rs/moq-video/src/encode/backend/mod.rs:323-344`), emit a one-time warning when measured encode time exceeds the frame interval naming the fixes (smaller size, hardware encoder, or the `openh264` feature), and update stale docs (`doc/bin/cli.md`, `doc/lib/rs/moq-video.md`) (rejected: making `kodecs-h264` opt-in by name; closing as upstream-only; refusing by an arbitrary resolution cutoff).

Background: [moq-dev/moq#12637](https://github.com/moq-dev/moq/pull/12637) (not yet in `origin/release`) added `kodecs-h264` to the default software encoder fallback list without warning when software encoding cannot keep up with real time or updating the CLI and `moq-video` docs.

Guidance:

1. **One-time slow-encode warning (`rs/moq-video/src/encode/backend/kodecs_h264.rs`)**:
   - Compute and store the target frame interval from `config.framerate` along with a `warned_slow: bool` flag on `KodecsH264`.
   - Measure elapsed wall time around `self.encoder.encode(...)` in `KodecsH264::encode`. On the first frame where `elapsed > frame_interval`, set `warned_slow = true` and emit a single `tracing::warn!` reporting the encode duration, frame interval, and dimensions, naming the three fixes: a smaller size, a hardware encoder, or building with the `openh264` feature.
   - Update the stale comment above `SOFTWARE` in `rs/moq-video/src/encode/backend/mod.rs:320` that says only OpenH264 exists as a software fallback.
2. **Update stale docs**:
   - `doc/bin/cli.md:342-343`, `:413`, and `:456`: reflect that default builds include pure-Rust `kodecs-h264` software H.264, while the opt-in `openh264` feature selects the faster C++ software H.264 backend.
   - `doc/lib/rs/moq-video.md:18-19,24-26`: list `kodecs-h264` in the encode/decode backend table and update the software fallback paragraph to explain default `kodecs-h264` vs opt-in `openh264`.
   - Check `doc/bin/obs.md:156` for the same stale `openh264`-required wording and update if needed.
3. **Tests**:
   - Add a unit test in `rs/moq-video/src/encode/backend/kodecs_h264/test.rs` verifying the threshold check and one-time latch so the warning triggers once when encode duration exceeds the frame interval without altering encoded output.

Public API: none. Wire: none.

## Closes

- [#12824](https://github.com/moq-dev/moq/issues/12824)
