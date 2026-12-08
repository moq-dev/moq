# [M] Android capture from the Kotlin SDK

## Goal

An Android app using the Kotlin SDK publishes the camera and the screen through
`moq-video`'s capture, proven on a device: camera permission and revocation, a
fresh MediaProjection consent for each session, the foreground service, resize
and rotation (the catalog `rotation` keeps a turned phone upright), and
releasing the capture and encoder when Android stops the projection or revokes
the camera. Frames reach MediaCodec without a CPU readback. Non-goals: iOS
capture, a CPU-copy fallback.

## Plan

Rust owns capture and codecs on mobile, settled in the 2026-09-30 audit.
[moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) landed the Rust
half: Camera2 capture through the NDK and a MediaCodec encoder input surface
that draws a camera or decoder `HardwareBuffer` without a CPU copy. The screen
and rotation work is its own quests (Required below); this quest is the Kotlin
SDK on top of them and the end-to-end device proof.

Decided 2026-12-08 (maintainer, /quest-run):

- ✅ Bindings reach Android capture through a platform-neutral capture object in
  `moq-ffi`: camera listing, modes, and a publish call mirroring
  `encode::publish_capture`, so frames stay in Rust and every binding gains
  native capture at once (rejected: an opaque `HardwareBuffer` frame input on
  `MoqVideoProducer`, which costs a JNI crossing and a buffer lifetime contract
  per frame; a Kotlin-only entry point, which splits the bindings).
  [Android screen capture](/quest/0.22.x-later/android-screen-capture.md) adds
  that object.
- ✅ MediaProjection: Rust hands Kotlin the encoder's input `Surface` (an
  `ImageReader` window through `ANativeWindow_toSurface`, via a JNI entry
  beside the TLS bootstrap since UniFFI cannot pass a jobject), and the Kotlin
  wrapper owns consent, the foreground service, `createVirtualDisplay`, and
  closing the capture from `MediaProjection.Callback.onStop` (rejected: Kotlin
  owns the `ImageReader` and passes each `HardwareBuffer` in, a JNI call per
  frame).
- ✅ Catalog rotation: the app reports the display rotation through a setter
  the Kotlin wrapper drives from its rotation callback, Rust combines it with
  the Camera2 sensor orientation and updates the catalog when it changes
  (rejected: Rust asks the display through JNI, which needs a Context and a
  listener or timer in native code; sensor orientation only, wrong once the
  phone turns). [Android capture rotation](/quest/0.22.x-later/android-capture-rotation.md)
  builds it.

Here, the Kotlin wrapper adds the camera half over that capture object:
request `android.permission.CAMERA`, open the camera capture, and end it
cleanly when the permission is revoked or the camera is taken by another app.
Then prove camera and screen publishing from a Kotlin sample on a device,
including a rotation while publishing, with the read-back counter the Rust
device tests use staying at zero. See the
[Android MediaProjection lifecycle](https://developer.android.com/media/grow/media-projection).

Mobile capture does not gate the next breaking cut.

## Required

- [Android screen capture](/quest/0.22.x-later/android-screen-capture.md) - the `moq-ffi` capture object and the MediaProjection surface
- [Android capture rotation](/quest/0.22.x-later/android-capture-rotation.md) - catalog `rotation` from the sensor and display

## Related

- [iOS capture](/quest/m3/mobile-capture-ios.md) - the other half of mobile, which
  reuses an existing backend rather than adding one
- [Android NDK dev shell](/quest/0.24.0/android-ndk-dev-shell.md) - lets agents build and lint Android locally
