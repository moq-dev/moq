# [XL] Android capture

## Goal

`moq-video` captures on Android: Camera2 or CameraX for the camera and
MediaProjection for the screen, feeding the existing MediaCodec encoder.

## Plan

Rust owns capture and codecs on mobile, settled in the 2026-09-30 audit. MediaCodec encode/decode already exist in moq-video. Reuse them rather than
planning a second backend family. The remaining capture and native Surface
integration needs NDK/JNI lifecycle, synchronization, and actual device proof.

This is the Android SDK's media path, not a Rust-only extra. Frames cross `moq-ffi` as opaque `HardwareBuffer`/`Surface` handles rather than
copies. Rust-native consumers benefit too (the same gap that made `iroh-live`
reimplement the native layer).

The current MediaCodec encoder converts every input to I420 and queues an
NV12 byte buffer. Its native surface input is part of this quest. The
decoder's `HardwareBuffer` output does not provide that input path. Extend the
existing encoder and prove on-device that capture reaches it without a CPU
readback.

`moq-tokio` already reaches into Android through JNI for `tls::init_android`,
so the mechanism exists.

Prove the path from the Kotlin SDK on a device: camera permission and
revocation, a fresh MediaProjection consent for each session, foreground
service lifecycle, resize and rotation, and releasing the capture and
encoder when Android stops the projection. See the
[Android MediaProjection lifecycle](https://developer.android.com/media/grow/media-projection).

Capture sets the catalog `rotation` from the sensor and display orientation,
like browser capture, so a phone held in portrait plays upright.

Mobile capture does not gate the next breaking cut.

## Waiting

- Maintainer: Land the Rust half of Android capture as its own PR? [#10868](https://github.com/moq-dev/moq/pull/10868) adds Camera2 camera capture to `moq-video` and a MediaCodec encoder input surface that draws a camera or decoder `HardwareBuffer` without a CPU copy. The rest of this quest (MediaProjection screen capture, the Kotlin SDK proof, catalog rotation) waits on the API questions below.
  - Land it and rewrite this quest to the rest (Recommended) - additive and independently deployable, and the rest needs the API answers first
  - Keep the PR open until the whole quest lands - one change, but a much larger diff held on every decision
- Maintainer: How should the bindings reach Android capture? `moq-ffi` builds `moq-video` without `capture` today and takes CPU pixels through `MoqVideoProducer`, and a binding feature must reach every language together.
  - A platform-neutral capture object (Recommended) - `moq-ffi` turns on `capture` and exports camera listing, modes, and a publish call mirroring `encode::publish_capture`, so frames stay in Rust and every binding gains native capture at once
  - An opaque `HardwareBuffer` frame input on `MoqVideoProducer` - apps keep their own CameraX pipeline, at a JNI crossing and a buffer lifetime contract per frame
  - A Kotlin-only entry point - smallest, but the bindings diverge and iOS needs its own
- Maintainer: How does a MediaProjection reach the encoder? Its consent needs an Activity result and a `mediaProjection` foreground service, so native code cannot start it.
  - Rust hands Kotlin an input `Surface` (Recommended) - `moq-ffi` creates the `ImageReader` and returns its window as an `android.view.Surface` (`ANativeWindow_toSurface`, through a JNI entry beside the TLS bootstrap, since UniFFI cannot pass a jobject); the Kotlin wrapper gets consent, runs the service, calls `createVirtualDisplay` on it, and closes the capture from `MediaProjection.Callback.onStop`, and frames take the camera's no-copy path
  - Kotlin owns the `ImageReader` and passes each `HardwareBuffer` in - simpler lifetimes in Rust, at a JNI call per frame
- Maintainer: Where does capture's catalog `rotation` get the display rotation? Camera2 reports the sensor orientation natively, but the display rotation lives in Java and changes at runtime, and `capture::Stream` has no rotation yet.
  - The app reports it (Recommended) - `capture::Stream` gains a rotation combining the sensor orientation with a display rotation the Kotlin wrapper sets from its rotation callback, and the publisher updates the catalog when it changes, with no polling
  - Rust asks the display through JNI - needs a Context and a listener or timer driven from native code
  - Sensor orientation only - right for an app locked to one orientation, wrong once the phone turns
- Maintainer (PC): Prove the no-readback path on an Android phone or emulator, which no host here has: with the workspace-hack disabled as `rs/justfile` describes, `just rs android-test` must pass `reencodes_a_hardware_buffer_without_reading_it_back`, and, as a user holding `android.permission.CAMERA` (a root shell, say), `bash sh/local.sh cargo ndk -t <abi> --platform 26 test --locked -p moq-video --features capture --lib -- --ignored camera2::` must pass `encodes_the_camera_without_reading_it_back`. The first logs the re-encoded luma, near 48 on top and 208 below when the picture is upright.

## Related

- [iOS capture](/quest/m3/mobile-capture-ios.md) - the other half of mobile, which
  reuses an existing backend rather than adding one
