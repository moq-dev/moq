# [L] Headless mobile and native player and publisher SDK

## Goal

Mobile and native apps on iOS and Android can watch and publish MoQ broadcasts through a shared headless Rust player and publisher engine (`rs/moq-watch`, `rs/moq-publish`, and `rs/moq-ffi`) with native surfaces and AEC, keeping core `Moq` and `dev.moq` bindings UI-framework-free. Non-goals: opt-in UI chrome packages (`MoqUI`, `moq-ui`), platform-native codec stacks beside Rust, Flutter/React Native/Unity views, JS framework wrappers (`@moq/signals/react` stays removed per `#9956`), or third-party player plugins (Shaka, Video.js, ExoPlayer, FFmpeg).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`):

- ✅ Shared Rust player and publisher crates (`rs/moq-watch` and `rs/moq-publish`) wrapped by `rs/moq-ffi` so core `Moq` and `dev.moq` stay headless and UI-framework-free (rejected: building synced Player/Publisher inside `moq-ffi` alone without reusable Rust crates; bundling UI framework deps inside core `Moq`/`dev.moq`; keeping `moq-ffi` low-level and reimplementing sync/ABR in Swift and Kotlin).
- ✅ Updated 2026-12-10 (maintainer, `/quest-plan` backlog audit): moved `mobile-sdk/` to `0.24` so it does not gate `0.23`.
- Decided 2026-12-25 (afk, /quest-afk): ✅ narrow this epic to the headless Rust crates and FFI bindings (`publish-crate`, `ffi-watch-publish`, `ffi-surfaces-and-aec`) and prune the separate `swift-ui`, `kotlin-ui`, and Android rotation/screen-capture quests during backlog cleanup (rejected: keeping opt-in SwiftUI/Compose UI chrome quests blocked on unbuilt chains).

This epic README owns the final cross-platform verification and documentation once all remaining children merge:

- Verify end-to-end iOS and Android headless flows (publish camera and microphone with AEC from one mobile target, watch with ABR on the other, plus desktop interop).
- Update `doc/lib/swift/`, `doc/lib/kt/`, `doc/lib/layers.md`, and `doc/setup/repository.md` with the `watch`, `publish`, and FFI surface/AEC guides.
- File a follow-up issue to try and promote the mobile player and publisher SDK.

Public API: additive (`rs/moq-watch`, `rs/moq-publish`, and `moq-ffi` watch/publish/AEC/surface bindings). Wire: none.
