# [L] Bind moq-watch and moq-publish through moq-ffi and wrappers

## Goal

`rs/moq-ffi` and all retained language wrappers (`swift/`, `kt/`, `py/`, `go/`, `cpp/`) expose the turnkey `watch` (`Player`) and `publish` (`Broadcast`) layers backed by `rs/moq-watch` and `rs/moq-publish`, giving every native binding a headless one-object watch and publish API mirroring `@moq/watch` and `@moq/publish`. Non-goals: UI views (`MoqUI`/`moq-ui` live in sibling quests) or breaking existing `net`/`media`/`audio`/`video` APIs.

## Plan

- Wire `moq-watch` and `moq-publish` (including capture and playback features on iOS, macOS, Android, and desktop targets) into `rs/moq-ffi`, and enable those features in the published mobile FFI binary build scripts (XCFramework and Android JNI `.so` builds, which currently build only with `openh264`) so apps adding opt-in `MoqUI` or `moq-ui` get working capture and playback out of the prebuilt artifacts without requiring a local Rust toolchain. Keep `MoqUI` and `moq-ui` opt-in UI packages.
- Expose `MoqWatchPlayer` and `MoqPublishBroadcast` (plus config/state/stats/device records and native frame/surface delivery) through UniFFI.
- Mirror the new `watch` and `publish` submodules consistently across `swift/` (`Watch`, `Publish`), `kt/` (`dev.moq.watch`, `dev.moq.publish`), `py/` (`moq.watch`, `moq.publish`), `go/` (`moq.dev/moq/watch`, `moq.dev/moq/publish`), and `cpp/` (`moq::Watch*`, `moq::Publish*`), following `doc/lib/layers.md` and `rs/moq-ffi/AGENTS.md` (Dart is retired in [moq-dev/moq#11332](https://github.com/moq-dev/moq/pull/11332)).
- Support linking a `Watch.Player`'s audio playback canceller into a `Publish.Broadcast` for full-duplex AEC, updating viewport dimensions for ABR, toggling pause/mute/delay/rotation, and observing broadcast status and stats asynchronously.
- Verify with cross-language integration tests (`just test interop --all`) publishing and watching a loopback broadcast through the new bindings, plus mobile XCFramework/JNI artifact build checks.

Public API: additive `watch` and `publish` modules across `moq-ffi` and every language wrapper. Wire: none.

## Required

- [Extract reusable rs/moq-watch synced player crate](/quest/0.22.x/media-transport-bench/watch-crate.md) - Rust player engine wrapped by `moq-ffi`
- [Extract reusable rs/moq-publish capture and publisher crate](/quest/0.24/mobile-sdk/publish-crate.md) - Rust publisher engine wrapped by `moq-ffi`
- [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/0.24/mobile-sdk/ffi-surfaces-and-aec.md) - zero-copy surfaces and AEC handles exposed alongside watch/publish
