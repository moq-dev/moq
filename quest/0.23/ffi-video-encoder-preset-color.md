# [M] Expose video encoder preset, color space, and applied settings in moq-ffi

## Goal

Expose `moq-video`'s `Preset`, `Color`, and `Sink::applied()` / `Sink::name()` cleanly in-place on `MoqVideoEncoderOutput`, `MoqVideoEncoderInput`, `MoqVideoEncoder`, and `MoqVideoProducer` across `moq-ffi` and every language binding scheduled to ship in `0.23` (C, C++, Python, Kotlin, Swift, and Go) once `0.23` (`phase = "breaking"`) opens, unblocking `moq-dev/obs`'s internal MoQ video encoder adapter without temporary `0.22.x` additive shims or changes to retiring `rs/libmoq`.

## Plan

Decided 2026-12-12 (maintainer, `/quest-import`): ✅ wait for `0.23` (`phase = "breaking"`) to add `preset` and `color` cleanly in-place on `MoqVideoEncoderOutput`/`MoqVideoEncoderInput` alongside `name()`/`applied()` methods across the bindings shipping in `0.23`, rather than shipping throwaway additive builders in `0.22.x` (rejected: `0.22.x` additive builder + `0.23` consolidation; closing without exposure).

- Coordinate with the `0.23` FFI exporter / generated C switch ([ffi-exporter](/quest/m3/ffi-exporter.md)) and `rs/libmoq` retirement ([c-retire](/quest/m3/release/c-retire.md), as `0.22` is the final `libmoq` line): target `moq-ffi` and the active generated C/C++/Python/Kotlin/Swift/Go wrappers scheduled to ship in `0.23`, skipping hand-written `rs/libmoq` ABI additions unless `libmoq` is still retained at implementation time.
- `rs/moq-ffi/src/video.rs`:
  - Expose `moq_video::encode::Preset` (`LowLatency`, `Balanced`, `Quality`), `moq_video::Color` (matrix, range, primaries, transfer, defaulting to `None` / `Color::infer` when omitted), and `moq_video::encode::Applied` (effective preset, controls string, `cut`, `frame_drops`) using future-proof shapes matching the active FFI layer (`rs/moq-ffi/AGENTS.md` or the post-exporter binding conventions if migrated).
  - Add `preset` to `MoqVideoEncoderOutput`, `color` to `MoqVideoEncoderInput`, and `name()` / `applied()` methods on both `MoqVideoEncoder` and `MoqVideoProducer`.
- Update every shipping language binding and ergonomic wrapper together per `AGENTS.md` Cross-Package Sync (`c/`, `cpp/`, `py/moq-rs`, `kt/moq`, `swift/Sources/Moq`, and `go/wrapper/video`).
- Verify preset selection, SDR color space propagation (BT.601/BT.709, full/limited range) into bitstream VUI, and `name()`/`applied()` reporting on OpenH264 (and hardware backends where available), and run `just test interop --all`.
- Downstream consumer: `moq-dev/obs` `quest/m1/obs-moq-video/adapter.md` waits on this quest and its `0.23` FFI release.

Public API: breaking (`0.23` in-place fields and new methods across `moq-ffi` and shipping language bindings). Wire: none.

## Closes

- [#11391](https://github.com/moq-dev/moq/issues/11391)

## Related

- [Replace UniFFI with rust2-ffi](/quest/m3/ffi-exporter.md) - `0.23` FFI exporter switch that sets the binding shapes
- [Retire the hand-written libmoq crate](/quest/m3/release/c-retire.md) - retires `rs/libmoq` after `0.22` in favor of generated C bindings
