# [M] Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi

## Goal

`rs/moq-ffi` and every language wrapper (`swift/`, `kt/`, `py/`, `go/`, `dart/`, `cpp/`) expose zero-copy native video surfaces on both Apple (`CVPixelBuffer` decode and encode input) and Android (`AHardwareBuffer` decode output and native `Surface` encode input), plus `moq-audio`'s Sonora `aec::Processor`, `bus` mixer, and DTX `Activity`, so mobile and native binding apps avoid CPU pixel copies and can run full-duplex echo cancellation. Non-goals: SwiftUI/Compose views or high-level player/publisher wrappers (owned by sibling quests).

## Plan

- Preserve the existing `MoqVideoSurface` sealed enum (`PixelBuffer`, `Unknown` in `rs/moq-ffi/src/video.rs:1033`) and `MoqVideoProducer` declaration (`rs/moq-ffi/src/video.rs:530`) unchanged while `version.json` is in `phase = "additive"`, because `sh/api-diff/breaks.awk` treats any added line inside an existing FFI declaration as a break and Kotlin callers with exhaustive `when` over `MoqVideoSurface` would fail to compile. Per `rs/moq-ffi/AGENTS.md:6`, decoded Android `Surface::HardwareBuffer` frames continue mapping to `MoqVideoSurface::Unknown` until the `0.23.0` API phase; expose Android `AHardwareBuffer` access through a new top-level UniFFI function/typed accessor returning an opaque release-managed handle, and expose zero-copy native surface encode input (`CVPixelBuffer` on Apple, native `Surface`/`HardwareBuffer` on Android) through a new additive UniFFI surface-producer object (matching the additive object pattern in `ios-screen-broadcast-extension.md`), without altering existing CPU `Vec<u8>` paths.
- Expose `moq_audio::aec::Processor` (AEC3/NS/AGC2), `moq_audio::bus` (`Bus`, `Strip`, `Mix`, `Minus`), and `moq_audio::Activity` as new additive UniFFI objects/records in `rs/moq-ffi/src/audio.rs` and mirror the API across every UniFFI wrapper (`swift/`, `kt/`, `py/`, `go/`, `dart/`, `cpp/`, and `libmoq` per `AGENTS.md` Cross-Package Sync).
- Verify with `just api-diff --deny` (confirming zero breaks), host unit tests for AEC/bus bindings, Android/iOS compile checks, and `just test interop --all`.

Public API: additive types and methods in `moq-ffi` and all language bindings. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) merges Android MediaCodec Surface input in `moq-video`. Check: PR #10868 is merged.

## Related

- [Android capture from the Kotlin SDK](/quest/m3/mobile-capture-android.md) - Kotlin camera and screen capture over the `moq-ffi` capture object
