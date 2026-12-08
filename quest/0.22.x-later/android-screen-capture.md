# [L] Android screen capture via MediaProjection

## Goal

Android apps using `moq-ffi` and the Kotlin SDK can capture the device screen via `MediaProjection` into `moq-video`'s zero-copy hardware surface encoder with full consent, foreground-service, resize/rotation, and stop lifecycle handling. Non-goals: Camera2 capture ([moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868)) or CPU-copy fallback paths.

## Plan

Split out of the Android capture work after draft [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) scoped itself to `rs/moq-video`'s Rust Camera2 and MediaCodec surface input. [Android capture from the Kotlin SDK](/quest/m3/mobile-capture-android.md) builds the Kotlin camera half on this quest's capture object and proves both on a device.

Decided 2026-12-06 (maintainer, `/quest-import` of [moq-dev/moq#10900](https://github.com/moq-dev/moq/issues/10900)): ✅ Rust creates the `AImageReader` and hands Kotlin its window as an `android.view.Surface` (rejected: Kotlin passing each `HardwareBuffer` into Rust over JNI, one JNI call per frame).

- **`moq-ffi` capture handle ownership:** `rs/moq-ffi/Cargo.toml:41-49` currently disables `moq-video`'s `capture` feature and exposes no capture handle yet, and `#10868` only touches `rs/moq-video`. Unless an earlier quest adds the platform-neutral `moq-ffi` capture object first, this quest owns introducing that shared `moq-ffi` capture handle (mirrored across language wrappers per Cross-Package Sync) so Android camera, Android `MediaProjection`, and [Android capture rotation](/quest/0.22.x-later/android-capture-rotation.md) share one owner.
- Rust creates the `AImageReader` and exposes its `ANativeWindow` as an `android.view.Surface` to Kotlin, keeping frames in Rust with zero per-frame JNI calls.
- Kotlin manages per-session `MediaProjection` consent, the foreground service, `VirtualDisplay` lifecycle (resize and rotation), and closing the capture when Android stops the projection.
- Verify on a real Android device with no CPU readback.

Public API: additive capture handle and surface plumbing in `moq-video`, `moq-ffi`, and language wrappers. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) merges the Rust MediaCodec surface input and Android Camera2 foundation. Check: PR #10868 is merged.

## Closes

- [#10900](https://github.com/moq-dev/moq/issues/10900)

## Related

- [Android capture rotation](/quest/0.22.x-later/android-capture-rotation.md) - catalog rotation reporting on the same capture handle
