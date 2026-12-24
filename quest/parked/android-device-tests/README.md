# Real-device Android testing

## Goal

`moq-video` (MediaCodec encode/decode, Surface/HardwareBuffer, and Camera2) and the Kotlin SDK (`dev.moq` / `dev.moq:moq-ffi`) are verified automatically on real Android hardware (locally on a dedicated USB Android phone for fast debugging and nightly on cloud device farms: Firebase Test Lab, with BrowserStack App Automate as an optional second provider, for multi-SoC vendor breadth) using one shared Android instrumentation harness over an in-process loopback relay. Non-goals: gating pull requests or the merge queue on cloud device farms, testing against external relays over farm networks, or sweeping thousands of devices.

## Plan

All real-device execution shares one Android instrumentation harness and build recipe producing a host app APK + `androidTest` APK pair per target ABI (`x86_64` for the KVM emulator; one `arm64-v8a` pair reused across the local USB phone, Firebase Test Lab, and BrowserStack App Automate). Both the in-process Rust JNI test library and Kotlin `androidTest` suites run as JUnit cases over an in-process loopback QUIC relay. `just rs android-test` remains available for quick Rust-only `adb` iteration.

Public API: none. Wire: none.

## Related

- [desktop USB Android test phone](https://github.com/kixel-ai/dotfiles/issues/1176) - local dedicated Android phone on `desktop` with USB disconnect alerts
- [Android screen capture](/quest/0.24/android-screen-capture.md) - future on-device `MediaProjection` tests riding on this harness
- [Android capture rotation](/quest/0.24/android-capture-rotation.md) - future on-device orientation checks riding on this harness
- [Turnkey mobile SDK](/quest/0.24/mobile-sdk/README.md) - future Android watch/publish end-to-end tests riding on this harness
- [Mobile completion](/quest/0.24/mobile-completion.md) - end-to-end iOS and Android verification
