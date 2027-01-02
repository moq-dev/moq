# [M] Adopt pure-Rattle async drivers in snek ffi and rewrite moq-gst as a direct mir2llvm C-ABI plugin

## Goal

Complete Stage 3 of [snek-ffi-v2.md](/quest/parked/snek-ffi-v2.md) and retire the remaining Rust binding/plugin crates (`rs/moq-ffi` Rust `staticlib` drivers, `rs/moq-gst`, and `rs/moq-android-test`):

1. Switch `moq-ffi`'s `snek ffi` facade (active Python, C++, C; compile-compat Go, Swift, Kotlin) off transitional Rust `tokio` / `moq-tokio` / `moq-audio` / `moq-video` `staticlib` drivers onto pure-Rattle async event-loop drivers (`kixel-ai/snek#929`, `#962`) over our canonical Rattle crates (`moq_host`, `kuic`, `moq_watch`, `moq_publish`, `moq_audio_*`, `moq_video_*`, with `kixel-ai/rind` `rind-c` and thin OS/GPU/audio C shims as the only `[foreign]` code), and move `rs/moq-android-test` onto the `snek ffi` Kotlin/Android harness.
2. Replace `rs/moq-gst` (~13.9k LOC on `gstreamer-rs` + `tokio`) with a native Rattle GStreamer plugin (`rattle/moq_gst`, compiled via `mir2llvm` / `snek ffi` directly to `gstmoq.so` / `.dylib` / `.dll` using C-ABI plugin exports from `kixel-ai/snek#962` and `kixel-ai/rattle#239`–`#240`), deleting `gstreamer-rs` and `rs/moq-gst`.

Non-goals: expanding frozen Go, Swift, or Kotlin wrapper APIs beyond compile-compat/bug-fix tier (`rs/moq-ffi/AGENTS.md`); breaking published Python, C++, C, or GStreamer element/pad names or properties outside a breaking cycle.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ complete the FFI and GStreamer exit from Rust once `kixel-ai/snek#929` and `#962` enable pure-Rattle async drivers inside `snek ffi` libraries and C-ABI plugin exports (rejected: keeping a permanent Rust `tokio` `staticlib` inside `moq-ffi` and keeping `rs/moq-gst` on `gstreamer-rs`).

### Steps

1. **Pure-Rattle async `moq-ffi` driver (`Stage 3`):**
   - Replace the linked Rust `moq-tokio` / `moq-audio` / `moq-video` `staticlib` from [snek-ffi-v2.md](/quest/parked/snek-ffi-v2.md) with an embedded native Rattle worker/event-loop thread (`kixel-ai/snek#929`, `#962`) calling native Rattle `kuic`, `moq_host`, `moq_watch`, `moq_publish`, `rattle/moq_audio_{bus,dsp,io}`, and `rattle/moq_video_{math,encode,decode,io}` (plus `rind-c` TLS).
   - Preserve every carried-over `snek-ffi-v2.md` invariant (`asyncio` running-loop preference, `py/moq-ffi/tests/test_fork.py` post-`fork` safety, Android API 26+ AARs/symbols, single-invocation C callbacks, zero-copy reads) and migrate `rs/moq-android-test` onto the `snek ffi` Kotlin/Android test suite, deleting `rs/moq-android-test` and Rust `rs/moq-ffi` driver code.
2. **Native Rattle GStreamer plugin (`rattle/moq_gst`):**
   - Rewrite `rs/moq-gst`'s pad/caps/timestamp/buffer/state-machine logic in `#![never_panics]` `#![total]` Rattle (`rattle/moq_gst`), exporting `GST_PLUGIN_DEFINE` / element C-ABI symbols directly via `mir2llvm` + `kixel-ai/snek#962` against runtime-loaded/linked `libgstreamer-1.0` (`kixel-ai/rattle#239`–`#241`), passing `rs/moq-gst/smoke.sh` and deleting `rs/moq-gst` and `gstreamer-rs`.
3. **Verify:** Run `snek prove --check`, `just py check`, `just py pytest`, `just cpp check`, `just c check`, `just go check`, `just kt check`, GStreamer `smoke.sh`, `just test interop --changed origin/main`, and `just ci`.

Public API: none (FFI and GStreamer element interfaces preserved). Wire: none.

## Role

- advice - pure-Rattle `snek ffi` runtime cutover and `mir2llvm` C-ABI GStreamer plugin

## Waiting

- kixel-ai/snek: land OS-hosted `snek ffi` libraries (`#929`) and pure-Rattle async event-loop drivers + C-ABI plugin exports (`#962`). Check that `#929` and `#962` are closed and published in the pinned `snek` release.
- kixel-ai/rattle: land `extern "C" fn` callbacks (`#239`) and C FFI primitives (`#240`). Check that `#239` and `#240` are closed and pinned in `snek.toml`.

## Required

- [Migrate moq-ffi off UniFFI to snek ffi v2](/quest/parked/snek-ffi-v2.md) - completes Stage 1–2 migration off UniFFI before retiring the transitional Rust `staticlib` driver in Stage 3
- [Rewrite moq-watch, moq-publish, moq-transcode, moq-audio, and moq-video cores in native Rattle](/quest/0.24/rattle-media/README.md) - provides the `0.24` native Rattle media cores consumed by pure-Rattle `moq-ffi`
- [Replace Rust OS/GPU/audio FFI shells in moq-audio and moq-video with native Rattle foreign shims](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md) - removes Rust hardware/OS drivers linked into `moq-ffi`

## Related

- [Retire the hand-written libmoq crate](/quest/parked/c-retire.md) - retires `rs/libmoq` once generated `moq-c` publishes

## Hosts

- linux - proving, `snek ffi` builds, GStreamer `smoke.sh`, and interop verification
- macos - macOS/iOS FFI and Swift/Python/C++ verification
- windows - Windows FFI verification
