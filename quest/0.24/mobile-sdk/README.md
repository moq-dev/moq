# [L] Headless native player and publisher SDK

## Goal

Native apps (including `moq-dev/obs` and Python/C++ consumers) can watch and publish MoQ broadcasts through a shared headless Rust player and publisher engine (`rs/moq-watch`, `rs/moq-publish`, and `rs/moq-ffi`) across active bindings (`py/`, `cpp/`, and generated `c/`), keeping core bindings UI-framework-free. Non-goals: opt-in UI chrome packages (`MoqUI`, `moq-ui`), mobile zero-copy GPU surfaces (parked in [ffi-surfaces-and-aec](/quest/parked/ffi-surfaces-and-aec.md)), new feature wrappers in frozen `go/`/`swift/`/`kt/`, platform-native codec stacks beside Rust, Flutter/React Native/Unity views, JS framework wrappers (`@moq/signals/react` stays removed per `#9956`), or third-party player plugins (Shaka, Video.js, ExoPlayer, FFmpeg).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`):

- ✅ Shared Rust player and publisher crates (`rs/moq-watch` and `rs/moq-publish`) wrapped by `rs/moq-ffi` so core bindings stay headless and UI-framework-free (rejected: building synced Player/Publisher inside `moq-ffi` alone without reusable Rust crates; bundling UI framework deps inside core bindings; keeping `moq-ffi` low-level and reimplementing sync/ABR in each wrapper).
- ✅ Updated 2026-12-10 (maintainer, `/quest-plan` backlog audit): moved `mobile-sdk/` to `0.24` so it does not gate `0.23`.
- Decided 2026-12-25 (afk, /quest-afk): ✅ narrow this epic to the headless Rust crates and FFI bindings and prune the separate `swift-ui`, `kotlin-ui`, and Android rotation/screen-capture quests during backlog cleanup (rejected: keeping opt-in SwiftUI/Compose UI chrome quests blocked on unbuilt chains).
- Decided 2026-12-27 (maintainer, `/quest-plan` roadmap refocus): ✅ freeze `go/`, `swift/`, and `kt/` wrappers to bug-fixes and compile compatibility only, and park mobile-only FFI quests ([ffi-surfaces-and-aec](/quest/parked/ffi-surfaces-and-aec.md) and [android-tls-content-provider](/quest/parked/android-tls-content-provider.md)), keeping `publish-crate` and headless `ffi-watch` / `ffi-publish` here in `0.24` for Rust, Python, and C++ (`moq-dev/obs`).
- Note 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): `rs/moq-watch` and `rs/moq-publish` do **not** stay hand-written Rust permanently - their playout/ABR/simulcast/publisher state machines move into single-source native Rattle in [watch-and-publish-core.md](/quest/0.24/rattle-media/watch-and-publish-core.md) (building on [rattle-playout-spike.md](/quest/0.23.x/rattle-playout-spike.md)), published to `crates.io` via `mir2rs` and consumed natively by `snek ffi` ([ffi-pure-rattle-and-gst-plugin.md](/quest/parked/rattle-native-exit/ffi-pure-rattle-and-gst-plugin.md)).

This epic README owns the final verification and documentation once [publish-crate](/quest/0.24/mobile-sdk/publish-crate.md), [ffi-watch](/quest/0.24/mobile-sdk/ffi-watch.md), and [ffi-publish](/quest/0.24/mobile-sdk/ffi-publish.md) merge:

- Verify end-to-end headless watch and publish flows across Rust, Python, and C++ (including OBS-style decoded frames and pulled PCM audio with ABR).
- Update `doc/lib/py/`, `doc/lib/cpp/`, `doc/lib/layers.md`, and `doc/setup/repository.md` with the `watch` and `publish` guides.
- File a follow-up issue to try and promote the native player and publisher SDK.

Public API: additive (`rs/moq-watch`, `rs/moq-publish`, and `moq-ffi` watch/publish bindings for active wrappers). Wire: none.

## Related

- [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/parked/ffi-surfaces-and-aec.md) - parked mobile GPU surfaces and AEC bindings
