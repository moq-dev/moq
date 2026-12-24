# Turnkey mobile and native player and publisher SDK

## Goal

Mobile apps on iOS and Android can watch and publish MoQ broadcasts with drop-in SwiftUI/UIKit and Jetpack Compose/View components backed by a shared Rust player and publisher engine (`rs/moq-watch`, `rs/moq-publish`, and `rs/moq-ffi`), making mobile as easy to adopt as `<moq-watch>` and `<moq-publish>` on web. Non-goals: platform-native codec stacks beside Rust, Flutter/React Native/Unity views, JS framework wrappers (`@moq/signals/react` stays removed per `#9956`), or third-party player plugins (Shaka, Video.js, ExoPlayer, FFmpeg).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`):

- ✅ Shared Rust player and publisher crates (`rs/moq-watch` and `rs/moq-publish`) wrapped by `rs/moq-ffi`, with opt-in `MoqUI` (SwiftUI/UIKit/AppKit) and `moq-ui` (Jetpack Compose/View) companion packages so core `Moq` and `dev.moq` stay headless and UI-framework-free (rejected: building synced Player/Publisher inside `moq-ffi` alone without reusable Rust crates; bundling UI framework deps inside core `Moq`/`dev.moq`; keeping `moq-ffi` low-level and reimplementing sync/ABR in Swift and Kotlin).
- ✅ Milestone `0.22.x-later` as Wave 2 patch-safe additive work (rejected: `0.24.0` next cycle). Updated 2026-12-10 (maintainer, `/quest-plan` backlog audit): ✅ moved `mobile-sdk/` and mobile capture follow-ups (`android-capture-rotation`, `android-screen-capture`, `ios-screen-broadcast-extension`) to `0.24` so they do not gate `0.23` (rejected: also moving `bench-coverage/`, `use-case-*`, or `transcode-broadcast/`).

This epic README owns the final cross-platform verification and documentation once all children merge:

- Verify end-to-end iOS and Android sample flows (publish camera and microphone with AEC from one mobile target, watch with ABR and rotation on the other, plus desktop interop).
- Update `doc/lib/swift/`, `doc/lib/kt/`, `doc/lib/layers.md`, and `doc/setup/repository.md` with the turnkey `watch`, `publish`, `MoqUI`, and `moq-ui` guides.
- File a follow-up issue to try and promote the mobile player and publisher SDK.

Public API: additive (`rs/moq-watch`, `rs/moq-publish`, `moq-ffi` watch/publish/AEC/surface bindings, opt-in `MoqUI` and `moq-ui` packages). Wire: none.

## Related

- [Mobile completion](/quest/0.24/mobile-completion.md) - verifies the underlying Rust capture and codec path on iOS and Android
