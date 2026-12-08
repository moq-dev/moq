# [M] Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi

## Goal

`rs/moq-ffi` and every language wrapper (`swift/`, `kt/`, `py/`, `go/`, `dart/`, `cpp/`) expose zero-copy native video surfaces on both Apple (`CVPixelBuffer` decode and encode input) and Android (`AHardwareBuffer` decode output and native `Surface` encode input), plus `moq-audio`'s Sonora `aec::Processor`, `bus` mixer, and DTX `Activity`, so mobile and native binding apps avoid CPU pixel copies and can run full-duplex echo cancellation. Non-goals: SwiftUI/Compose views or high-level player/publisher wrappers (owned by sibling quests).

## Plan

- Remove the Apple-only `HAS_SURFACE` gate in `rs/moq-ffi/src/video.rs:1259`: expose `Surface::HardwareBuffer` (`AHardwareBuffer` pointer with safe lifetime/release handle) on Android alongside `CVPixelBuffer` on Apple.
- Add zero-copy native surface input to `MoqVideoProducer` (`CVPixelBuffer` on Apple, native `Surface`/`HardwareBuffer` on Android) without breaking the existing CPU `Vec<u8>` path.
- Expose `moq_audio::aec::Processor` (AEC3/NS/AGC2), `moq_audio::bus` (`Bus`, `Strip`, `Mix`, `Minus`), and `moq_audio::Activity` in `rs/moq-ffi/src/audio.rs` and mirror the API across every UniFFI wrapper (`swift/`, `kt/`, `py/`, `go/`, `dart/`, `cpp/`, and `libmoq` per `AGENTS.md` Cross-Package Sync).
- Respect `rs/moq-ffi/AGENTS.md`: keep new enum variants additive (no breaking changes to caller-read open enums during `phase = "additive"`).
- Verify with host unit tests for AEC/bus bindings, Android/iOS compile checks, and `just test interop --all`.

Public API: additive types and methods in `moq-ffi` and all language bindings. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) merges Android MediaCodec Surface input in `moq-video`. Check: PR #10868 is merged.

## Related

- [Android capture](/quest/m3/mobile-capture-android.md) - introduces the underlying Android `Surface` encoder path
