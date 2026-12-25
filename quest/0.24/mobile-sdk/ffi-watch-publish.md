# [L] Bind moq-watch and moq-publish through moq-ffi and wrappers

## Goal

`rs/moq-ffi` and all retained language wrappers (`swift/`, `kt/`, `py/`, `go/`, `cpp/`) expose the turnkey `watch` (`Player`) and `publish` (`Broadcast`) layers backed by `rs/moq-watch` and `rs/moq-publish`, giving every native binding (including headless OBS-style consumers needing decoded video frames, pulled PCM audio, automatic rendition ranking/switching, decode fallback, and stall recovery) a headless one-object watch and publish API mirroring `@moq/watch` and `@moq/publish`. This lets `moq-dev/obs` delete its local C++ rendition ranking and switching logic without adding throwaway ranked-list catalog APIs across every binding. Non-goals: UI views (`MoqUI`/`moq-ui` live in sibling quests) or breaking existing `net`/`media`/`audio`/`video` APIs.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13830](https://github.com/moq-dev/moq/issues/13830)):

- ✅ Fold `#13830` into this quest so the bound `moq-watch` `Player` covers headless OBS-style playback (decoded frames, pulled PCM, automatic rendition ranking/switching, decode fallback, and stall recovery) and `moq-dev/obs` can delete its local C++ ranking/switching (`plugin/src/moq-source.cpp:43,652-698,1125-1167`), instead of adding throwaway ranked-list catalog helpers over `MoqCatalog`'s `HashMap` renditions (`rs/moq-ffi/src/media.rs:126-130`) across every binding (rejected: separate `[S]` ranked catalog lists quest, or closing). Note [moq-dev/moq#13827](https://github.com/moq-dev/moq/pull/13827) (merged on `main`) keeps UniFFI, and per `rs/moq-ffi/AGENTS.md` every retained language wrapper updates together.

- **Upfront timing-model check (before wiring FFI)**: verify that `rs/moq-watch`'s `Player` timing model (`rs/moq-watch/src/lib.rs:1-45`, `select.rs:65`, `player.rs:546,557`: `moq_mux::sync` presentation clock, `frames()`, `pcm()`, `clock()`, `playhead()`) fits OBS's own A/V clock and media-source push/pull expectations (`moq-dev/obs` `plugin/src/moq-source.cpp:43,652-698,1125-1167`), resolving any clock/pull-mode gap in `moq-watch` before locking the FFI surface.
- Wire `moq-watch` and `moq-publish` (including capture and playback features on iOS, macOS, Android, and desktop targets) into `rs/moq-ffi`, and enable those features in the published mobile FFI binary build scripts (XCFramework and Android JNI `.so` builds, which currently build only with `openh264`) so apps adding opt-in `MoqUI` or `moq-ui` get working capture and playback out of the prebuilt artifacts without requiring a local Rust toolchain. Keep `MoqUI` and `moq-ui` opt-in UI packages.
- Expose `MoqWatchPlayer` and `MoqPublishBroadcast` (plus config/state/stats/device records and native frame/surface delivery) through UniFFI. Ensure `MoqWatchPlayer` exposes the headless playback surface (`frames()` decoded video frames, `pcm()` pulled PCM audio alongside optional speaker output, automatic rendition ranking/switching backed by `rs/hang/src/catalog/{audio/mod.rs:76,video/mod.rs:143}` `ranked()` and `rs/moq-watch/src/select.rs:65`, decode fallback, and stall recovery).
- Mirror the new `watch` and `publish` submodules consistently across `swift/` (`Watch`, `Publish`), `kt/` (`dev.moq.watch`, `dev.moq.publish`), `py/` (`moq.watch`, `moq.publish`), `go/` (`moq.dev/moq/watch`, `moq.dev/moq/publish`), and `cpp/` (`moq::Watch*`, `moq::Publish*`), following `doc/lib/layers.md` and `rs/moq-ffi/AGENTS.md` (Dart is retired in [moq-dev/moq#11332](https://github.com/moq-dev/moq/pull/11332)).
- Support linking a `Watch.Player`'s audio playback canceller into a `Publish.Broadcast` for full-duplex AEC, updating viewport dimensions for ABR, toggling pause/mute/delay/rotation, and observing broadcast status and stats asynchronously.
- Verify with cross-language integration tests (`just test interop --all`) publishing and watching a loopback broadcast through the new bindings (including headless frame + pulled-PCM consumption and rendition switching), plus mobile XCFramework/JNI artifact build checks.

Public API: additive `watch` and `publish` modules across `moq-ffi` and every language wrapper. Wire: none.

## Required

- [Extract reusable rs/moq-publish capture and publisher crate](/quest/0.24/mobile-sdk/publish-crate.md) - Rust publisher engine wrapped by `moq-ffi`
- [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/0.24/mobile-sdk/ffi-surfaces-and-aec.md) - zero-copy surfaces and AEC handles exposed alongside watch/publish

## Closes

- [#13830](https://github.com/moq-dev/moq/issues/13830)

## Related

- [Hang rendition start/end windows for barge-in, splicing, and DVR](/quest/0.23/hang-rendition-window.md) - updates `moq-watch` rendition selection and draining for windowed renditions
- [Move rendition-switch audio resume trim into moq-audio and bindings](/quest/0.24/audio-decoder-resume-trim.md) - sibling OBS audio cleanup in `moq-audio` and `moq-ffi`
