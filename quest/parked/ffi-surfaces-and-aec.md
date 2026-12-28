# [M] Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi

## Goal

`rs/moq-ffi` and every retained language wrapper (`swift/`, `kt/`, `py/`, `go/`, `cpp/`) expose zero-copy native video surfaces on both Apple (`CVPixelBuffer` decode and encode input) and Android (`AHardwareBuffer` decode output and native `Surface` encode input), plus `moq-audio`'s Sonora `aec::Processor`, `bus` mixer, and DTX `Activity`, so mobile and native binding apps avoid CPU pixel copies and can run full-duplex echo cancellation. Non-goals: SwiftUI/Compose views or high-level player/publisher wrappers (owned by sibling quests).

## Plan

- Preserve the existing `MoqVideoSurface` sealed enum (`PixelBuffer`, `Unknown` in `rs/moq-ffi/src/video.rs:1033`) unchanged while `version.json` is in `phase = "additive"`, because `sh/api-diff/breaks.awk` treats a new enum variant as a break and Kotlin callers with exhaustive `when` over `MoqVideoSurface` would fail to compile. Per `rs/moq-ffi/AGENTS.md:6`, decoded Android `Surface::HardwareBuffer` frames continue mapping to `MoqVideoSurface::Unknown` until the `0.23.0` API phase; expose Android `AHardwareBuffer` access through a new top-level UniFFI function/typed accessor returning an opaque release-managed handle, and expose zero-copy native surface encode input (`CVPixelBuffer` on Apple, native `Surface`/`HardwareBuffer` on Android) through new additive UniFFI methods or a surface-producer object, without altering existing CPU `Vec<u8>` paths.
- Expose `moq_audio::aec::Processor` (AEC3/NS/AGC2), `moq_audio::bus` (`Bus`, `Strip`, `Mix`, `Minus`), and `moq_audio::Activity` as new additive UniFFI objects/records in `rs/moq-ffi/src/audio.rs` and mirror the API across every retained wrapper (`swift/`, `kt/`, `py/`, `go/`, and `cpp/` per `AGENTS.md` Cross-Package Sync; not [`libmoq`](/quest/parked/c-retire.md), whose final line is 0.22). Note: per the 2026-12-25 decision on [#14139](https://github.com/moq-dev/moq/issues/14139), native-Rattle `kodecs-aec` ([moq-dev/kodecs#582](https://github.com/moq-dev/kodecs/issues/582)) supersedes Sonora once available; keep the `moq-ffi` AEC surface engine-agnostic so swapping `moq-audio::aec::Processor` onto `kodecs-aec` requires no binding API break.
- Prove Android camera and screen capture from the Kotlin SDK on a device, with frames crossing `moq-ffi` as opaque `HardwareBuffer`/`Surface` handles rather than copies ([Android capture](/quest/0.24/mobile-capture-android.md) proves the Rust path alone).
- Verify with `just api-diff --deny` (confirming zero breaks), host unit tests for AEC/bus bindings, Android/iOS compile checks, and `just test interop --all`.

Public API: additive types and methods in `moq-ffi` and all language bindings. Wire: none.

## Required

- [Android capture](/quest/0.24/mobile-capture-android.md) - introduces the underlying Android `Surface` encoder path

## Related

- [#14139](https://github.com/moq-dev/moq/issues/14139) - `kodecs-aec` supersedes Sonora across browser and native AEC
- [Browser Acoustic Echo Cancellation via wasm32 kodecs-aec AudioWorklet](/quest/0.23.x/browser-wasm-aec.md) - browser counterpart targeting `kodecs-aec`
