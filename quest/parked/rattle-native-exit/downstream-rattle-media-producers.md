# [M] Expose curated native Rattle media producer interfaces for Vulkan/H.264 and Opus

## Goal

Expose curated, pinned native Rattle `[external]` media producer interfaces on `rattle/moq_video_{pipeline,io}` (Vulkan opaque-FD + timeline-semaphore NVENC/RADV hardware H.264 encode with fail-closed capability detection and catalog probing, plus encoder-agnostic software H.264 encode preferring `kodecs-h264` over OpenH264) and `rattle/moq_audio_core` (Opus encode with resampling and `reanchor`/`discontinuity`), avoiding an unsafe C ABI hop in `moq-ffi`, and prove one measured vertical slice from an isolated downstream `[c]` staticlib and standalone native binary under ASan/TSan (covering device-loss, wrong-device, double-close, cancellation, and Rust-vs-Rattle output/timestamp parity).

Non-goals: mirroring `rs/moq-video` or `rs/moq-audio` internals wholesale over a hand-written C ABI in `rs/moq-ffi`; duplicating hardware or software codecs owned by `moq-dev/kodecs`; retiring the existing Rust `moq-video`/`moq-audio` crates before downstream packaged integrations pass; migrating `moq-dev/demos` itself.

## Plan

Imported 2027-01-01 from [moq-dev/moq#15202](https://github.com/moq-dev/moq/issues/15202).

Decided 2027-01-01 (maintainer, `/quest-import` of `#15202`): ✅ plan `[M]` in `quest/parked/rattle-native-exit/` exposing curated native Rattle `[external]` producer crates (encoder-agnostic over `kodecs-h264`/OpenH264 + Vulkan opaque-FD + Opus) instead of introducing an unsafe C ABI hop in `moq-ffi` (rejected: exposing Vulkan opaque-FD/timeline-semaphore handles across `rs/moq-ffi`'s C ABI; keeping Rust `moq-video`/`moq-audio` permanently in downstream Rattle binaries).

### Verified baseline contracts on `origin/main`

- `rs/moq-video/src/frame/vulkan.rs:17-429`: `Device` (device/driver UUID, render node), `Plane`, `Memory::{OpaqueFd, DmaBuf}`, `Handles` (`memory` + `timeline` `OwnedFd`), `Format` (`Rgba8`/`Bgra8`), `Image` validation, `Timeline` (`ready`/`complete` monotonic handoff), `Slot`, `Frame` (single-backend read guard), and `Completion` (slot return on GPU signal vs teardown on failure).
- `rs/moq-video/src/encode/encoder.rs:80-670`: `Backend` (`Auto`, `Hardware`, `Software`, `Named`), `Preset`, `FrameDrops`, `Applied`, `Qp`, `Config`, and `Encoder` (`kodecs-h264` and OpenH264 software paths plus NVENC/Vulkan Video hardware paths).
- `rs/moq-video/src/encode/producer.rs:127`: `Producer` catalog rendition probing at construction and bandwidth-grant lifecycle.
- `rs/moq-audio/src/encode/producer.rs:105-1133`: `Producer` PCM remix, resampling/drift steering, `write`, `reanchor` (`:639`), and `discontinuity` (`:1133`).

### Steps

1. **Curated video producer `[external]` interface (`rattle/moq_video_{pipeline,io}`):**
   - Define opaque slot/timeline/fence handles with explicit allocator/free, device/driver UUID affinity, layout/stride/timescale ownership, and single-reader contracts matching `rs/moq-video/src/frame/vulkan.rs:17-429`.
   - Expose hardware Vulkan opaque-FD + timeline-semaphore H.264 encode (NVENC and Vulkan Video / RADV via `kodecs-{nvenc,vkvideo}`) and catalog rendition probing with explicit, fail-closed capability detection (reject unimportable handles or mismatched devices loudly rather than silently falling back).
   - Expose encoder-agnostic software H.264 encode (preferring `kodecs-h264`, with optional OpenH264 backend where enabled) for CPU RGBA/YUV frame publishing.
2. **Curated audio producer `[external]` interface (`rattle/moq_audio_core`):**
   - Expose PCM-to-Opus publishing with channel remix, sample-rate resampling, and explicit `reanchor` and `discontinuity` semantics matching `rs/moq-audio/src/encode/producer.rs:105-1133`.
3. **Measured vertical slice and sanitizer/parity proof:**
   - Build and test one isolated downstream native Rattle `[c]` staticlib (modeling `libgpu_bridge.a` linked into a C++17 host) and one standalone native Rattle publisher binary (modeling `rattle/boy`) consuming only the pinned `[external]` producer interfaces (zero Rust `moq-video`/`moq-audio`/`ash`).
   - Run under ASan and TSan covering: GPU reset / device-loss teardown, wrong-device UUID rejection, idempotent double-close, mid-encode cancellation, and Rust-vs-Rattle encoded output and timestamp parity.
   - Document the proven (Rattle MIR core) vs tested (Vulkan/NVENC/RADV/codec foreign shims) trust boundary and run `snek prove --check`, `just test interop --all`, and `just ci`.

Public API: additive (curated native Rattle `[external]` media producer interfaces). Wire: none.

## Role

- advice - curated native Rattle media producer interfaces, GPU/fence safety contracts, and ASan/TSan vertical-slice verification

## Required

- [Replace Rust OS/GPU/audio FFI shells in moq-audio and moq-video with native Rattle foreign shims](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md) - establishes native Rattle `moq_video_io` and `moq_audio_io` foreign shims over `kodecs-*`

## Waiting

- kixel-ai/snek: land hosted `[foreign]` linking (`#869`), OS-hosted `[c]` / `snek ffi` staticlib libraries with non-Rust C/system-library linking (`#929`), `mir2rs` platform-gated foreign shims (`#932`), runtime `dlopen`/`dlsym` (`#959`), and native Rattle async event-loop drivers (`#962`). Check that `#869`, `#929`, `#932`, `#959`, and `#962` are closed and published in the pinned `snek` release.

## Closes

- [#15202](https://github.com/moq-dev/moq/issues/15202)

## Related

- [Expose a curated native Rattle client runtime facade for downstream binaries](/quest/parked/rattle-native-exit/downstream-rattle-client-runtime.md) - sibling client runtime facade consumed alongside these media producers
- [Rewrite moq-watch, moq-publish, moq-transcode, moq-audio, and moq-video cores in native Rattle](/quest/0.24/rattle-media/README.md) - `0.24` pure Rattle audio and video cores
- [Migrate moq-ffi off UniFFI to snek ffi v2](/quest/parked/snek-ffi-v2.md) - separate FFI binding generator migration
- [Expose zero-copy Windows D3D11 and Linux DMA-BUF decoded surfaces in moq-ffi](/quest/0.23.x/ffi-desktop-gpu-surfaces.md) - decoded-surface FFI boundary for reference
- [moq-dev/demos#190](https://github.com/moq-dev/demos/pull/190) - downstream zero-Rust Rattle consumer plan

## Hosts

- linux - primary proving, Vulkan/NVENC/RADV hardware validation, and ASan/TSan vertical-slice verification (`x86_64` and `aarch64`)
- x86_64
- aarch64
