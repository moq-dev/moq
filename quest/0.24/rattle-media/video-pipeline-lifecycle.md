# [M] Rewrite moq-video encode/decode pipeline lifecycle and recovery cores in native Rattle

## Goal

Move `rs/moq-video`'s non-driver encode/decode pipeline state machines (encoder/decoder session lifecycles, bounded frame-queue scheduling, concealed picture-loss and IDR recovery, and hardware/software backend capability priority selection across `kodecs-{h264,h265,nvenc,vaapi,v4l,mediacodec,mediafoundation,videotoolbox,vkvideo}`) into a proven `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_video_pipeline`), emitting via `rs/moq-video/build.rs` (`snek`/`mir2rs` + `snek rs materialize` / `snek rs verify-package`), and leaving only thin GPU/camera/window driver FFI shells ahead of [native-audio-video-foreign-shims.md](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md).

Non-goals: ABR/geometry/color/scaler math (split into parallel [video-abr-and-geometry.md](/quest/0.24/rattle-media/video-abr-and-geometry.md)); duplicating codecs owned by `moq-dev/kodecs`; removing Vulkan/CUDA/ObjC/Win32/PipeWire Rust driver wrappers here; breaking `rs/moq-video` public APIs.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap, split into two `[M]` quests in review): ✅ isolate `rs/moq-video`'s session lifecycle, queue bounds, IDR recovery, and backend selection into a dedicated `[M]` native Rattle crate with linear teardown guarantees proven in 64-bit MIR.

### Steps

1. **Build and prove `rattle/moq_video_pipeline`:**
   - Implement `#![never_panics]` `#![total]` Rattle modules for encoder/decoder session lifecycles, bounded input/output frame queues, concealed picture-loss and IDR recovery (`0.24/video-concealed-picture-loss.md`), and hardware/software backend priority selection.
   - Prove bounded frame-queue depths and leak-free handle teardown across cancel/close/reset in 64-bit Rattle MIR; upload MIR via `snek upload`.
2. **Cut `rs/moq-video` pipeline orchestration over:**
   - Emit `rattle/moq_video_pipeline` via `rs/moq-video/build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`), route pipeline lifecycle/recovery/selection modules through it, and delete superseded hand-written Rust orchestration.
   - Document proven-vs-tested trust boundaries in `rs/moq-video/README.md`.
3. **Verify:** Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-video`, `just rs cross-lint-changed`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle video pipeline lifecycle state machines and 64-bit MIR proofs

## Related

- [Rewrite moq-video ABR, geometry, color/HDR, and YUV scaler math in native Rattle](/quest/0.24/rattle-media/video-abr-and-geometry.md) - sibling `moq-video` math/ABR migration
- [Replace Rust OS/GPU/audio FFI shells in moq-audio and moq-video with native Rattle foreign shims](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md) - retires remaining Vulkan/CUDA/ObjC/Win32/PipeWire Rust driver wrappers

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
