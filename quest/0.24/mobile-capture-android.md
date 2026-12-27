# [XL] Android capture

## Goal

`moq-video` captures on Android: Camera2 or CameraX for the camera and
MediaProjection for the screen, feeding the existing MediaCodec encoder.

## Plan

Rust owns capture and codecs on mobile, settled in the 2026-09-30 audit. MediaCodec encode/decode already exist in moq-video. Reuse them rather than
planning a second backend family. The remaining capture and native Surface
integration needs NDK/JNI lifecycle, synchronization, and actual device proof.

This quest covers the Rust path in `moq-video`, which closes the gap that made
`iroh-live` reimplement the native layer. Passing `HardwareBuffer`/`Surface`
handles through `moq-ffi` and proving them from the Kotlin SDK is parked in
[ffi-surfaces-and-aec](/quest/parked/ffi-surfaces-and-aec.md) while `kt/` is
frozen.

Closed draft [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) has a
Camera2 and MediaCodec surface path to start from. It was closed on 2026-12-23,
untested on a phone and with an unresolved deadlock flushing four pictures.

The current MediaCodec encoder converts every input to I420 and queues an
NV12 byte buffer. Its native surface input is part of this quest. The
decoder's `HardwareBuffer` output does not provide that input path. Extend the
existing encoder and prove on-device that capture reaches it without a CPU
readback.

`moq-tokio` already reaches into Android through JNI for `tls::init_android`,
so the mechanism exists.

Prove the path on a device from a minimal test app that calls Rust over JNI: camera permission and
revocation, a fresh MediaProjection consent for each session, foreground
service lifecycle, resize and rotation, and releasing the capture and
encoder when Android stops the projection. See the
[Android MediaProjection lifecycle](https://developer.android.com/media/grow/media-projection).

Capture sets the catalog `rotation` from the sensor and display orientation,
like browser capture, so a phone held in portrait plays upright.

Mobile capture does not gate the next breaking cut.
