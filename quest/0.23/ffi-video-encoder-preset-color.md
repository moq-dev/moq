# [M] Expose video encoder preset, color space, and applied settings in moq-ffi

## Goal

Expose `moq-video`'s `Preset`, `Color`, and `Sink::applied()` / `Sink::name()` cleanly in-place on `MoqVideoEncoderOutput`, `MoqVideoEncoderInput`, `MoqVideoEncoder`, and `MoqVideoProducer` across `moq-ffi`, `libmoq` (C/C++), Python, Kotlin, Swift, and Go once `0.23` (`phase = "breaking"`) opens, unblocking `moq-dev/obs`'s internal MoQ video encoder adapter without temporary `0.22.x` additive shims.

## Plan

Decided 2026-12-12 (maintainer, `/quest-import`): ✅ wait for `0.23` (`phase = "breaking"`) to add `preset` and `color` cleanly in-place on `MoqVideoEncoderOutput`/`MoqVideoEncoderInput` (and `libmoq` C structs) alongside `name()`/`applied()` methods across every wrapper, rather than shipping throwaway additive builders in `0.22.x` (rejected: `0.22.x` additive builder + `0.23` consolidation; closing without exposure).

- `rs/moq-ffi/src/video.rs`:
  - Expose `moq_video::encode::Preset` (`LowLatency`, `Balanced`, `Quality`), `moq_video::Color` (matrix, range, primaries, transfer, defaulting to `None` / `Color::infer` when omitted), and `moq_video::encode::Applied` (effective preset, controls string, `cut`, `frame_drops`) using future-proof UniFFI shapes per `rs/moq-ffi/AGENTS.md`.
  - Add `preset` to `MoqVideoEncoderOutput`, `color` to `MoqVideoEncoderInput`, and `name()` / `applied()` methods on both `MoqVideoEncoder` and `MoqVideoProducer`.
- Update every language binding and ergonomic wrapper together per `AGENTS.md` Cross-Package Sync: `rs/libmoq`, `c/`, `cpp/`, `py/moq-rs`, `kt/moq`, `swift/Sources/Moq`, and `go/wrapper/video`.
- Verify preset selection, SDR color space propagation (BT.601/BT.709, full/limited range) into bitstream VUI, and `name()`/`applied()` reporting on OpenH264 (and hardware backends where available), and run `just test interop --all`.
- Downstream consumer: `moq-dev/obs` `quest/m1/obs-moq-video/adapter.md` waits on this quest and its `moq-ffi-v*` release.

Public API: breaking (`0.23` in-place record/C-struct fields and new methods across `moq-ffi` and all language wrappers). Wire: none.

## Closes

- [#11391](https://github.com/moq-dev/moq/issues/11391)
