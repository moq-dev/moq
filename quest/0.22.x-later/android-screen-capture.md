# [M] Android screen capture via MediaProjection

## Goal

Android apps using `moq-ffi` and the Kotlin SDK can capture the device screen via `MediaProjection` into `moq-video`'s zero-copy hardware surface encoder with full consent, foreground-service, resize/rotation `Surface` lifecycle, and stop handling, building on the shared capture handle from [moq-ffi-capture](/quest/0.22.x-later/moq-ffi-capture.md).

Non-goals: Camera2 capture ([moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868)), CPU-copy fallback paths, or the platform-neutral 7-language `moq-ffi` capture API ([moq-ffi-capture](/quest/0.22.x-later/moq-ffi-capture.md)).

## Plan

Split out of the Android capture work after draft [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) scoped itself to `rs/moq-video`'s Rust Camera2 and MediaCodec surface input (deleting `quest/m3/mobile-capture-android.md` when it merges).

Decided 2026-12-06 (maintainer, `/quest-import` of [moq-dev/moq#10900](https://github.com/moq-dev/moq/issues/10900)): ✅ Rust creates the `AImageReader` and hands Kotlin its window as an `android.view.Surface` (rejected: Kotlin passing each `HardwareBuffer` into Rust over JNI, one JNI call per frame).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ extract the 7-language platform-neutral `moq-ffi` capture handle into [moq-ffi-capture](/quest/0.22.x-later/moq-ffi-capture.md) and narrow this quest to Android `MediaProjection` + Android-only `ANativeWindow_toSurface` JNI bridging in `rs/moq-ffi/src/android.rs` and `kt/moq/src/androidMain` (rejected: keeping 7-language FFI capture inside this quest; Drop).

Steps:
- Add Android screen-capture source construction in `rs/moq-video` (creating `AImageReader` and exposing its `ANativeWindow` pointer/handle) and define whether `VirtualDisplay` resize/rotation recreates `AImageReader`/`Surface` or reconfigures cleanly without leaking native buffers.
- Bridge `ANativeWindow` -> `android.view.Surface` via `ANativeWindow_toSurface` strictly inside Android-only JNI glue (`rs/moq-ffi/src/android.rs` + `kt/moq/src/androidMain`), keeping cross-platform `moq-ffi` signatures free of Android types (per `rs/moq-ffi/AGENTS.md`).
- Implement Kotlin-side per-session `MediaProjection` consent, foreground service, `VirtualDisplay` resize/rotation management, and stop cleanup on `MediaProjection.Callback.onStop`.
- Verify on a real Android device with zero CPU readback. Run `just check` and `just test interop --all`.

Public API: additive Android `MediaProjection` surface source in `moq-video` and Android-only Kotlin/JNI bridge on the shared `moq-ffi` capture handle. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) merges the Rust MediaCodec surface input and Android Camera2 foundation. Check: PR #10868 is merged.

## Required

- [Platform-neutral moq-ffi capture handle](/quest/0.22.x-later/moq-ffi-capture.md) - supplies the shared `moq-ffi` capture handle this extends with Android `MediaProjection`

## Closes

- [#10900](https://github.com/moq-dev/moq/issues/10900)

## Related

- [Android capture rotation](/quest/0.22.x-later/android-capture-rotation.md) - catalog rotation reporting on the same capture handle
