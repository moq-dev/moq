# [M] Fix Media Foundation H.264 exceeding bitrate cap on dual-GPU Windows hosts

## Goal

`moq-video`'s Windows Media Foundation H.264 encoder honors configured bitrate caps (`quality_under_a_cap` stays within the 2 Mbit/s ceiling instead of overshooting to ~6 Mbit/s) on dual-GPU Windows hosts (Intel iGPU + RTX 5060 Ti).

Non-goals: breaking public `moq-video` APIs or weakening `quality_under_a_cap`'s assertions.

## Plan

Tracked in [moq-dev/moq#10334](https://github.com/moq-dev/moq/issues/10334).

On a Windows host with Intel iGPU + RTX 5060 Ti, `rs/moq-video/src/encode/backend/mediafoundation.rs` (`quality_under_a_cap`) overshoots a 2 Mbit/s cap to ~6 Mbit/s (~3x), and `enumerate_encoder` picks the first hardware MFT without logging which MFT was selected.

Steps:
- Reproduce on the Windows GPU host and log which hardware MFT `MFTEnumEx` selected and which `CODECAPI_AVEncCommonRateControlMode` / `MeanBitRate` / `MaxBitRate` / `BufferSize` / `MIN_QP` properties it accepted or ignored.
- Fix the root cause in `rs/moq-video/src/encode/backend/mediafoundation.rs` (coordinating with open PR [moq-dev/moq#10110](https://github.com/moq-dev/moq/pull/10110) `feat/encode-qp-range` if still open), ensuring rate control stays bounded under `quality_under_a_cap`.
- Verify on real Windows hardware that `quality_under_a_cap` passes cleanly.

Public API: none. Wire: none.

## Hosts

- windows - requires a Windows GPU host with Media Foundation hardware H.264 MFTs

## Related

- [The Windows GPU tests run on a real GPU](/quest/0.22.x/windows-gpu-tests.md) - broader Windows GPU test suite enablement
- [Media Foundation adapter selection](/quest/0.22.x/mf-encode-adapter.md) - multi-GPU MFT selection

## Closes

- [#10334](https://github.com/moq-dev/moq/issues/10334)
