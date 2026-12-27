# [L] Bind moq-watch and moq-publish through moq-ffi and wrappers

## Goal

`rs/moq-ffi` and active native language wrappers (`py/`, `cpp/`, and generated `c/` once published; `go/`, `swift/`, and `kt/` are frozen to bug fixes and compile compatibility) expose the turnkey `watch` (`Player`) and `publish` (`Broadcast`) layers backed by `rs/moq-watch` and `rs/moq-publish`, giving headless consumers (including OBS-style consumers needing decoded video frames, pulled PCM audio, automatic rendition ranking/switching, decode fallback, and stall recovery) a headless one-object watch and publish API mirroring `@moq/watch` and `@moq/publish`. This lets `moq-dev/obs` delete its local C++ rendition ranking and switching logic without adding throwaway ranked-list catalog APIs across every binding. Non-goals: UI views, mobile GPU zero-copy surface handles (parked in [ffi-surfaces-and-aec](/quest/parked/ffi-surfaces-and-aec.md)), new feature wrappers in frozen `go/`/`swift/`/`kt/`, or breaking existing `net`/`media`/`audio`/`video` APIs.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13830](https://github.com/moq-dev/moq/issues/13830)):

- ✅ Fold `#13830` into this quest so the bound `moq-watch` `Player` covers headless OBS-style playback (decoded frames, pulled PCM, automatic rendition ranking/switching, decode fallback, and stall recovery) and `moq-dev/obs` can delete its local C++ ranking/switching (`plugin/src/moq-source.cpp:43,652-698,1125-1167`), instead of adding throwaway ranked-list catalog helpers over `MoqCatalog`'s `HashMap` renditions (`rs/moq-ffi/src/media.rs:126-130`) across every binding (rejected: separate `[S]` ranked catalog lists quest, or closing). Note [moq-dev/moq#13827](https://github.com/moq-dev/moq/pull/13827) (merged on `main`) keeps UniFFI, and per `rs/moq-ffi/AGENTS.md` every retained language wrapper updates together.

Decided 2026-12-27 (maintainer, `/quest-plan` roadmap refocus): ✅ freeze `go/`, `swift/`, and `kt/` wrappers to bug-fixes and compile compatibility only and park mobile-only zero-copy surfaces ([ffi-surfaces-and-aec](/quest/parked/ffi-surfaces-and-aec.md)), keeping `py/` and `cpp/` (for `moq-dev/obs`) active here without blocking on mobile surfaces.

- **Upfront timing-model check (before wiring FFI)**: verify that `rs/moq-watch`'s `Player` timing model (`rs/moq-watch/src/lib.rs:1-45`, `select.rs:65`, `player.rs:546,557`: `moq_mux::sync` presentation clock, `frames()`, `pcm()`, `clock()`, `playhead()`) fits OBS's own A/V clock and media-source push/pull expectations (`moq-dev/obs` `plugin/src/moq-source.cpp:43,652-698,1125-1167`), resolving any clock/pull-mode gap in `moq-watch` before locking the FFI surface.
- Wire `moq-watch` and `moq-publish` into `rs/moq-ffi` (keeping mobile GPU surface delivery out of scope until [ffi-surfaces-and-aec](/quest/parked/ffi-surfaces-and-aec.md) unparks).
- Expose `MoqWatchPlayer` and `MoqPublishBroadcast` (plus config/state/stats/device records and decoded frame/PCM delivery) through UniFFI. Ensure `MoqWatchPlayer` exposes the headless playback surface (`frames()` decoded video frames, `pcm()` pulled PCM audio alongside optional speaker output, automatic rendition ranking/switching backed by `rs/hang/src/catalog/{audio/mod.rs:76,video/mod.rs:143}` `ranked()` and `rs/moq-watch/src/select.rs:65`, decode fallback, and stall recovery).
- Mirror the new `watch` and `publish` submodules across the active native wrappers (`py/` `moq.watch` / `moq.publish` and `cpp/` `moq::Watch*` / `moq::Publish*`, plus `c/` once generated), keeping frozen `go/`, `swift/`, and `kt/` compiling cleanly without adding new wrapper APIs there.
- Support linking a `Watch.Player`'s audio playback canceller into a `Publish.Broadcast` for full-duplex AEC, updating viewport dimensions for ABR, toggling pause/mute/delay/rotation, and observing broadcast status and stats asynchronously.
- Verify with cross-language integration tests (`just test interop --all`) publishing and watching a loopback broadcast through the active bindings (including headless frame + pulled-PCM consumption and rendition switching).

Public API: additive `watch` and `publish` modules in `moq-ffi` and active wrappers (`py/`, `cpp/`). Wire: none.

## Required

- [Extract reusable rs/moq-publish capture and publisher crate](/quest/0.24/mobile-sdk/publish-crate.md) - Rust publisher engine wrapped by `moq-ffi`

## Closes

- [#13830](https://github.com/moq-dev/moq/issues/13830)

## Related

- [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/parked/ffi-surfaces-and-aec.md) - parked mobile GPU surfaces and AEC handles
- [Hang rendition start/end windows for barge-in, splicing, and DVR](/quest/0.23/hang-rendition-window.md) - updates `moq-watch` rendition selection and draining for windowed renditions
