# [M] Rewrite moq-video ABR, geometry, color/HDR, and YUV scaler math in native Rattle

## Goal

Move `rs/moq-video`'s pure rate/resolution adaptation, frame-geometry, and color/pixel-pipeline math (bitrate/target-latency/resolution ABR controller, rotation/crop/aspect/resize filter planning, HDR-to-SDR tone-map math, and software YUV/resize orchestration over `kodecs-yuv`) into a proven `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_video_math`), emitting `rs/moq-video` via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`) and deleting the superseded Rust math/scaler logic.

Non-goals: encode/decode session lifecycles and backend selection (split into parallel [video-encode-pipeline.md](/quest/0.24/rattle-media/video-encode-pipeline.md) and [video-decode-pipeline.md](/quest/0.24/rattle-media/video-decode-pipeline.md)); removing Vulkan/CUDA/ObjC/Win32/PipeWire Rust driver wrappers here (handled in [native-audio-video-foreign-shims.md](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md)); breaking `rs/moq-video` public APIs.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap, split into two `[M]` quests in review): ✅ split `rs/moq-video`'s pure logic (~89k total LOC including drivers) into two focused `[M]` quests (ABR/geometry/color math here, encode/decode pipeline lifecycle next) so each lands cleanly in one reviewable PR.

### Steps

1. **Build and prove `rattle/moq_video_math`:**
   - Implement `#![never_panics]` `#![total]` Rattle modules for bitrate/target-latency/resolution adaptation (`0.23.x/encoder-target-latency.md`, `0.23.x/feedback-bitrate-adaptation.md`), rotation/crop/aspect/resize filter planning (`0.23.x/video-render-rotation.md`, `0.23.x/video-resize-filter-quality.md`), HDR-to-SDR tone-map math (`0.24/render-hdr-to-sdr.md`), and software YUV/scaler orchestration over `kodecs-yuv`.
   - Prove overflow-free dimension, stride, crop, and timestamp arithmetic in 64-bit Rattle MIR; upload MIR via `snek upload`.
2. **Cut `rs/moq-video` math/ABR modules over:**
   - Add std-only zero-`build-dep` `rs/moq-video/build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`), route ABR/geometry/color/scaler modules through `rattle/moq_video_math`, and delete superseded hand-written Rust logic (replacing `fast_image_resize` / `jpeg-encoder` where `kodecs-yuv` or Rattle covers them).
   - Document proven-vs-tested trust boundaries in `rs/moq-video/README.md`.
3. **Verify:** Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-video`, `just rs cross-lint-changed`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle video ABR/geometry/color math and 64-bit MIR proofs

## Related

- [Rewrite moq-video encode pipeline lifecycle and queue scheduling in native Rattle](/quest/0.24/rattle-media/video-encode-pipeline.md) - sibling `moq-video` encode lifecycle migration
- [Rewrite moq-video decode pipeline lifecycle and picture-loss recovery in native Rattle](/quest/0.24/rattle-media/video-decode-pipeline.md) - sibling `moq-video` decode lifecycle migration
- [Replace Rust OS/GPU/audio FFI shells in moq-audio and moq-video with native Rattle foreign shims](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md) - retires remaining Vulkan/CUDA/ObjC/Win32/PipeWire Rust driver wrappers

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
