# [L] iOS whole-device screen capture via broadcast upload extension

## Goal

iOS apps using the Swift binding can publish the whole device's screen through a ReplayKit broadcast upload extension (`RPBroadcastSampleHandler`) running `moq-ffi`, VideoToolbox, and QUIC directly inside the extension with a zero-copy `CVPixelBuffer` handoff (no CPU pixel readback), verified under Apple's ~50 MB extension memory limit on a real iPhone, without changing in-app ReplayKit capture ([moq-dev/moq#10978](https://github.com/moq-dev/moq/pull/10978)) or non-iOS capture.

## Plan

Imported 2026-12-07 from [moq-dev/moq#11102](https://github.com/moq-dev/moq/issues/11102) (deferred from [moq-dev/moq#10978](https://github.com/moq-dev/moq/pull/10978), where the maintainer explicitly rejected dropping whole-device iOS screen capture). Tracked in `0.24` alongside sibling [Android screen capture via MediaProjection](/quest/0.24/android-screen-capture.md) and [mobile-sdk](/quest/0.24/mobile-sdk/README.md).

Decided 2026-12-07 (maintainer, `/quest-import` of [#11102](https://github.com/moq-dev/moq/issues/11102)):
- ✅ Publish directly inside `RPBroadcastSampleHandler` via `moq-ffi` + VideoToolbox + QUIC with a Swift-to-Rust zero-copy opaque `CVPixelBuffer` shim (rejected: forwarding frames over an App Group IPC ring buffer to the host app).

Implementation guidance:
- Build on the `moq-ffi` publish surface from [Bind moq-watch and moq-publish](/quest/0.24/mobile-sdk/ffi-watch-publish.md) and the iOS VideoToolbox capture foundation from [moq-dev/moq#10978](https://github.com/moq-dev/moq/pull/10978).
- Add an additive Swift/FFI entry point (a new UniFFI object, function, or method on an existing object; not a new field or enum variant if landing during `phase = "additive"`, per `sh/api-diff/breaks.awk`) accepting `CMSampleBuffer`/`CVPixelBuffer` frames from `RPBroadcastSampleHandler` without CPU readback, plus audio sample buffer handoff (app + mic audio) and clean broadcast finish/stop handling.
- Measure steady-state and peak RSS inside a real iOS Broadcast Upload Extension on a physical iPhone to confirm headroom under Apple's ~50 MB extension cap (tuning encoder/pool/socket buffers if needed).

Public API: additive Swift / `moq-ffi` broadcast-extension video/audio sample input surface (verify `just api-diff --deny` if landing in `phase = "additive"`). Wire: none.

## Hosts

- macos - Xcode and iOS SDK builds run on macOS (plus real iPhone verification)

## Required

- [Bind moq-watch and moq-publish through moq-ffi and wrappers](/quest/0.24/mobile-sdk/ffi-watch-publish.md) - the capture and publish entry point the extension builds on

## Closes

- [#11102](https://github.com/moq-dev/moq/issues/11102)

## Related

- [Android screen capture via MediaProjection](/quest/0.24/android-screen-capture.md) - Android sibling for whole-device screen capture
