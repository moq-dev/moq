# [S] Android capture reports picture rotation in the catalog

## Goal

Android camera capture reports combined sensor and display rotation in the hang catalog and updates it when device orientation changes, exposed through a mutable runtime control handle in `moq-video` and the shared capture handle in `moq-ffi` (and its language wrappers, excluding retiring `0.22.x` `rs/libmoq`), so portrait phone capture plays upright like browser capture.

Non-goals: screen capture ([moq-dev/moq#10900](https://github.com/moq-dev/moq/issues/10900)) or iOS capture.

## Plan

Split out of the Android capture work after draft [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) deferred display-rotation plumbing (and retires `quest/m3/mobile-capture-android.md` when it merges).

Decided 2026-12-06 (maintainer, `/quest-import` of [moq-dev/moq#10901](https://github.com/moq-dev/moq/issues/10901)): ✅ the app reports the display's current rotation through an additive setter, and Rust combines it with the camera sensor's orientation and updates the catalog when it changes (rejected: Rust querying the display through JNI, which adds JNI surface; sensor orientation only, which breaks once the phone turns).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ require [moq-ffi-capture](/quest/0.22.x-later/moq-ffi-capture.md) directly (fixing the ordering bug where this quest could previously close `#10901` before any FFI capture handle existed), add a mutable control handle / setter on `moq-video`'s `publish_capture` `Publication` (since `Publication` is currently read-only and `Driver::run(self)` consumes `self`), and use a typed quarter-turn rotation enum (`0` / `90` / `180` / `270`, mapping explicitly to `hang::catalog` rotation direction) (rejected: keeping `android-screen-capture.md` in `Related` only; scoping to Rust-only without Kotlin/FFI; Drop).

Steps:
- Add a typed quarter-turn `Rotation` enum (`Deg0`, `Deg90`, `Deg180`, `Deg270`, documenting clockwise vs counter-clockwise mapping to `hang::catalog` `rotation`) and an additive rotation setter on `moq-video`'s capture publication/control handle (`rs/moq-video/src/encode/capture.rs`), combining display rotation with Camera2 sensor orientation (front vs back facing) and publishing catalog updates when orientation changes.
- Expose the platform-neutral rotation setter on the shared `moq-ffi` capture handle and mirror across all `moq-ffi` language wrappers (`kt/`, `swift/`, `py/moq-rs`, `go/`, `dart/`, `cpp/moq/`, and unreleased `c/moq`; retiring `rs/libmoq` excluded) per Cross-Package Sync.
- Cover orientation math and catalog updates with host unit tests plus an on-device check. Run `just check` and `just test interop --all`.

Public API: additive typed rotation enum and runtime rotation setter on `moq-video` capture handle, `moq-ffi`, and language wrappers. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) merges Android Camera2 capture. Check: PR #10868 is merged.

## Required

- [Platform-neutral moq-ffi capture handle](/quest/0.22.x-later/moq-ffi-capture.md) - provides the shared `moq-ffi` capture handle so Kotlin/FFI rotation ships together with Rust

## Closes

- [#10901](https://github.com/moq-dev/moq/issues/10901)

## Related

- [Android screen capture](/quest/0.22.x-later/android-screen-capture.md) - Android `MediaProjection` capture on the same handle
