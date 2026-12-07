# [S] Stop OpenH264 from failing the encode on noisy frames at high bitrate caps

## Goal

`moq-video`'s OpenH264 backend encodes incompressible/noisy frames at generous bitrate caps (e.g. 320x240 at >= 1 Mbit/s) by sizing its allocation or falling back to a coarser quantizer instead of terminating the encoder with `Native:3` (`cmMallocMemeError`).

Non-goals: replacing OpenH264 or guaranteeing strict CBR on pure white noise.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10876](https://github.com/moq-dev/moq/issues/10876) (found during [moq-dev/moq#10605](https://github.com/moq-dev/moq/pull/10605)).

Verified on `main`: `rs/moq-video/src/encode/backend/openh264.rs` configures `MIN_QP = 22` and `RateControlMode::Bitrate` without explicit buffer/level/max-NAL sizing. On 320x240 white noise at >= 1 Mbit/s, OpenH264 returns `Native:3` (`cmMallocMemeError`) under both `FrameDrops::Allowed` and `FrameDrops::Never`, killing the encoder instead of trading quality.

Steps:
- Reproduce in a `moq-video` unit test with 320x240 noisy frames at 1 Mbit/s and 4 Mbit/s under `--features openh264`.
- Identify the failing OpenH264 allocation (likely internal bitstream buffer sized from H.264 level or resolution) and fix it at the root cause (configuring the level/buffer ceiling or retrying with a coarser QP floor without degrading normal bitrate-control tests in `rs/moq-video/src/encode/encoder.rs`).

Public API: none. Wire: none.

## Closes

- [#10876](https://github.com/moq-dev/moq/issues/10876)
