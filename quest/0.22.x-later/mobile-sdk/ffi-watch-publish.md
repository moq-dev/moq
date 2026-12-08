# [L] Bind moq-watch and moq-publish through moq-ffi and wrappers

## Goal

`rs/moq-ffi` and all UniFFI language wrappers (`swift/`, `kt/`, `py/`, `go/`, `dart/`, `cpp/`) expose the turnkey `watch` (`Player`) and `publish` (`Broadcast`) layers backed by `rs/moq-watch` and `rs/moq-publish`, giving every native binding a headless one-object watch and publish API mirroring `@moq/watch` and `@moq/publish`. Non-goals: UI views (`MoqUI`/`moq-ui` live in sibling quests) or breaking existing `net`/`media`/`audio`/`video` APIs.

## Plan

- Enable `moq-watch` and `moq-publish` (including opt-in capture/playback on mobile and desktop targets) behind `rs/moq-ffi` features and expose `MoqWatchPlayer` and `MoqPublishBroadcast` (plus config/state/stats/device records and native frame/surface delivery) through UniFFI.
- Mirror the new `watch` and `publish` submodules consistently across `swift/` (`Watch`, `Publish`), `kt/` (`dev.moq.watch`, `dev.moq.publish`), `py/` (`moq.watch`, `moq.publish`), `go/` (`moq.dev/moq/watch`, `moq.dev/moq/publish`), `dart/` (`package:moq/watch.dart`, `package:moq/publish.dart`), and `cpp/` (`moq::Watch*`, `moq::Publish*`), following `doc/lib/layers.md` and `rs/moq-ffi/AGENTS.md`.
- Support linking a `Watch.Player`'s audio playback canceller into a `Publish.Broadcast` for full-duplex AEC, updating viewport dimensions for ABR, toggling pause/mute/delay/rotation, and observing broadcast status and stats asynchronously.
- Verify with cross-language integration tests (`just test interop --all`) publishing and watching a loopback broadcast through the new bindings.

Public API: additive `watch` and `publish` modules across `moq-ffi` and every language wrapper. Wire: none.

## Required

- [Extract reusable rs/moq-watch synced player crate](/quest/0.22.x-later/mobile-sdk/watch-crate.md) - Rust player engine wrapped by `moq-ffi`
- [Extract reusable rs/moq-publish capture and publisher crate](/quest/0.22.x-later/mobile-sdk/publish-crate.md) - Rust publisher engine wrapped by `moq-ffi`
- [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/0.22.x-later/mobile-sdk/ffi-surfaces-and-aec.md) - zero-copy surfaces and AEC handles exposed alongside watch/publish
