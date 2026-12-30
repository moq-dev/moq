# [M] Bind moq-watch through moq-ffi and active wrappers

## Goal

`rs/moq-ffi` and active native language wrappers (`py/`, `cpp/`, and generated `c/` once published; `go/`, `swift/`, and `kt/` are frozen to bug fixes and compile compatibility) expose the turnkey `watch` (`Player`) layer backed by `rs/moq-watch`, giving headless consumers (including `moq-dev/obs` needing decoded video frames, pulled PCM audio, automatic rendition ranking/switching, decode fallback, and stall recovery) a headless one-object watch API mirroring `@moq/watch`. This lets `moq-dev/obs` delete its local C++ rendition ranking and switching logic without adding throwaway ranked-list catalog APIs across every binding.

Non-goals: binding `moq-publish` (split into [ffi-publish.md](/quest/0.24/mobile-sdk/ffi-publish.md) so `moq-watch` bindings run in parallel with [publish-crate.md](/quest/0.24/mobile-sdk/publish-crate.md)); UI views; mobile GPU zero-copy surface handles (parked in [ffi-surfaces-and-aec](/quest/parked/ffi-surfaces-and-aec.md)); new feature wrappers in frozen `go/`/`swift/`/`kt/`; or breaking existing `net`/`media`/`audio`/`video` APIs.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13830](https://github.com/moq-dev/moq/issues/13830)):
- ✅ Fold `#13830` into the bound `moq-watch` `Player` for headless OBS-style playback (decoded frames, pulled PCM, automatic rendition ranking/switching, decode fallback, and stall recovery) so `moq-dev/obs` can delete its local C++ ranking/switching (`plugin/src/moq-source.cpp:43,652-698,1125-1167`), instead of adding throwaway ranked-list catalog helpers over `MoqCatalog`'s `HashMap` renditions across every binding.

Decided 2026-12-27 (maintainer, `/quest-plan` roadmap refocus):
- ✅ Freeze `go/`, `swift/`, and `kt/` wrappers to bug-fixes and compile compatibility only and park mobile-only zero-copy surfaces ([ffi-surfaces-and-aec](/quest/parked/ffi-surfaces-and-aec.md)), keeping `py/` and `cpp/` (for `moq-dev/obs`) active here without blocking on mobile surfaces.

Split 2026-12-28 (`/quest-plan` parallelism audit) out of `ffi-watch-publish.md`: `rs/moq-watch` already exists on `main`, so binding `MoqWatchPlayer` has zero dependency on extracting `rs/moq-publish` ([publish-crate.md](/quest/0.24/mobile-sdk/publish-crate.md)) and runs in parallel with it.

Steps:
- **Upfront timing-model check (before wiring FFI)**: verify that `rs/moq-watch`'s `Player` timing model (`rs/moq-watch/src/lib.rs:1-45`, `select.rs:65`, `player.rs:546,557`: `moq_mux::sync` presentation clock, `frames()`, `pcm()`, `clock()`, `playhead()`) fits OBS's own A/V clock and media-source push/pull expectations (`moq-dev/obs` `plugin/src/moq-source.cpp:43,652-698,1125-1167`), resolving any clock/pull-mode gap in `moq-watch` before locking the FFI surface.
- Wire `moq-watch` into `rs/moq-ffi` (keeping mobile GPU surface delivery out of scope until [ffi-surfaces-and-aec](/quest/parked/ffi-surfaces-and-aec.md) unparks).
- Expose `MoqWatchPlayer` (plus config/state/stats records and decoded frame/PCM delivery, viewport dimension updates for ABR, pause/mute/delay controls, and broadcast status/stats observation) through UniFFI. Ensure `MoqWatchPlayer` exposes the headless playback surface (`frames()` decoded video frames, `pcm()` pulled PCM audio alongside optional speaker output, automatic rendition ranking/switching backed by `rs/hang/src/catalog/{audio/mod.rs:76,video/mod.rs:143}` `ranked()` and `rs/moq-watch/src/select.rs:65`, decode fallback, and stall recovery).
- If publishing is already bound, connect the player’s playback canceller to the `MoqPublishBroadcast` intake and test full-duplex AEC through the active wrappers. Otherwise expose an opaque playback canceller handle for the publish quest to connect and test.
- Mirror the new `watch` submodule across active native wrappers (`py/` `moq.watch` and `cpp/` `moq::Watch*`, plus `c/` once generated), keeping frozen `go/`, `swift/`, and `kt/` compiling cleanly without adding new wrapper APIs there.
- Verify with cross-language integration tests (`just test interop --all`) watching a loopback broadcast through the active bindings (including headless frame + pulled-PCM consumption and rendition switching).

Public API: additive `watch` module in `moq-ffi` and active wrappers (`py/`, `cpp/`). Wire: none.

## Closes

- [#13830](https://github.com/moq-dev/moq/issues/13830)

## Related

- [Bind moq-publish through moq-ffi and active wrappers](/quest/0.24/mobile-sdk/ffi-publish.md) - whichever binding lands second connects and tests full-duplex AEC
- [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/parked/ffi-surfaces-and-aec.md) - parked mobile GPU surfaces and AEC handles
