# [S] Android capture reports picture rotation in the catalog

## Goal

Android camera capture reports combined sensor and display rotation in the hang catalog and updates it when device orientation changes, so portrait phone capture plays upright like browser capture. Non-goals: screen capture (`#10900`) or iOS capture.

## Plan

Split out of the Android capture work after draft [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) deferred display-rotation plumbing. [Android capture from the Kotlin SDK](/quest/m3/mobile-capture-android.md) proves it on a device from Kotlin.

Decided 2026-12-06 (maintainer, `/quest-import` of [moq-dev/moq#10901](https://github.com/moq-dev/moq/issues/10901)): ✅ the app reports the display's current rotation through an additive setter, and Rust combines it with the camera sensor's orientation and updates the catalog when it changes (rejected: Rust querying the display through JNI, which adds JNI surface; sensor orientation only, which breaks once the phone turns).

- Add the additive display-rotation setter on `moq-video`'s capture handle (usable immediately from Rust once `#10868` lands), combine it with the Camera2 sensor orientation (accounting for front vs back facing), and publish updated catalog `rotation` metadata whenever orientation changes.
- Because `rs/moq-ffi/Cargo.toml:41-49` does not expose a `moq-ffi` capture handle yet, expose the matching platform-neutral setter through `moq-ffi` and the language wrappers once [Android screen capture](/quest/0.22.x-later/android-screen-capture.md) (or an earlier `moq-ffi` capture quest) introduces the shared capture handle.
- Cover orientation math and catalog updates with host unit tests plus an on-device check.

Public API: additive rotation setter on `moq-video` capture handles (and on `moq-ffi`/wrappers once the shared capture handle exists). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) merges Android Camera2 capture. Check: PR #10868 is merged.

## Closes

- [#10901](https://github.com/moq-dev/moq/issues/10901)

## Related

- [Android screen capture](/quest/0.22.x-later/android-screen-capture.md) - owns introducing the shared `moq-ffi` capture handle
