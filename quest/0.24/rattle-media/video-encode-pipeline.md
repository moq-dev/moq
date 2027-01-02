# [M] Rewrite moq-video encode pipeline lifecycle and queue scheduling in native Rattle

## Goal

Move `rs/moq-video`'s non-driver encode pipeline state machines (encoder session lifecycles, bounded input/output frame-queue scheduling, keyframe/GOP cadence, hardware/software encoder backend capability selection across `kodecs-{h264,h265,nvenc,vaapi,v4l,mediacodec,mediafoundation,videotoolbox,vkvideo}`, and capture-to-encode orchestration) into a proven `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_video_encode`), emitting via `rs/moq-video/build.rs` (`snek`/`mir2rs` + `snek rs materialize` / `snek rs verify-package`), and leaving only thin GPU/camera/window driver FFI shells ahead of [native-audio-video-foreign-shims.md](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md).

Non-goals: ABR/geometry/color/scaler math ([video-abr-and-geometry.md](/quest/0.24/rattle-media/video-abr-and-geometry.md)); decode lifecycle and concealed picture-loss/IDR recovery (split into parallel [video-decode-pipeline.md](/quest/0.24/rattle-media/video-decode-pipeline.md)); removing Vulkan/CUDA/ObjC/Win32/PipeWire Rust driver wrappers here; breaking `rs/moq-video` public APIs.

## Plan

Split 2027-01-02 (maintainer, 24h PR audit `/quest-plan`) from the former combined `video-pipeline-lifecycle.md` so 86k-LOC `rs/moq-video`'s pure logic splits cleanly across three honest `[M]` quests (math/ABR, encode pipeline, decode pipeline).

### Steps

1. **Build and prove `rattle/moq_video_encode`:**
   - Implement `#![never_panics]` `#![total]` Rattle modules for encoder session lifecycles, bounded encode input/output frame queues, keyframe/GOP scheduling, and hardware/software encoder backend priority selection.
   - Prove bounded frame-queue depths and leak-free handle teardown across cancel/close/reset in 64-bit Rattle MIR; upload MIR via `snek upload`.
2. **Cut `rs/moq-video` encode orchestration over:**
   - Emit `rattle/moq_video_encode` via `rs/moq-video/build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`), route encode lifecycle/scheduling/selection modules through it, delete superseded hand-written Rust orchestration, and update `rs/moq-video/README.md`.
3. **Verify:** Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-video`, `just rs cross-lint-changed`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle video encode lifecycle state machines and 64-bit MIR proofs

## Related

- [Rewrite moq-video ABR, geometry, color/HDR, and YUV scaler math in native Rattle](/quest/0.24/rattle-media/video-abr-and-geometry.md) - sibling `moq-video` math/ABR migration
- [Rewrite moq-video decode pipeline lifecycle and picture-loss recovery in native Rattle](/quest/0.24/rattle-media/video-decode-pipeline.md) - sibling `moq-video` decode lifecycle migration
- [Replace Rust OS/GPU/audio FFI shells in moq-audio and moq-video with native Rattle foreign shims](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md) - retires remaining Vulkan/CUDA/ObjC/Win32/PipeWire Rust driver wrappers

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
