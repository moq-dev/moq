# [L] Ship opt-in moq-ui Jetpack Compose and Android View player and publisher views

## Goal

`kt/` exports an opt-in `moq-ui` Android module (`dev.moq:moq-ui`) providing drop-in Jetpack Compose and Android View `MoqPlayerView` and `MoqPublishView` components (plus optional lightweight controls) over `dev.moq`'s `watch` and `publish` layers, mirroring `MoqUI` on Swift so an Android app can embed MoQ playback and camera publishing in a few lines while core `dev.moq` stays headless and JVM-compatible. Non-goals: reimplementing codecs or A/V sync in Kotlin, third-party UI dependencies, or Wear OS / Android TV chrome.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ ship Compose and Android View components in an opt-in `moq-ui` companion module rather than inside core `dev.moq` (rejected: pulling Android UI/Compose dependencies into headless JVM `dev.moq`; rewriting the player engine in Kotlin).

- Add `kt/moq-ui/` as a separate Android library Gradle module depending on `kt/moq`.
- `MoqPlayerView` (Compose composable and Android View wrapper): renders decoded `AHardwareBuffer` frames zero-copy onto an Android `SurfaceView`, forwards layout size changes to `watch.Player` for ABR and orientation matching, manages `AudioFocus` and Android `Lifecycle` pause/resume cleanly.
- `MoqPublishView` (Compose composable and Android View wrapper): shows camera preview, reports display rotation changes into `publish.Broadcast` (using the rotation setter from `android-capture-rotation`), exposes camera flip, mute, and `MediaProjection` screen-share consent hooks, and links `MoqPlayerView`'s AEC canceller when both are active.
- Add an optional minimal controls overlay (`MoqPlayerControls` / `MoqPublishControls`: play/pause, mute, rendition picker, status/latency badge) mirroring `<moq-watch-ui>`, `<moq-publish-ui>`, and Swift's `MoqUI` exact names, with no third-party UI libraries beyond AndroidX/Compose.
- Verify with Android Gradle build, unit/instrumented tests, and an on-device check.

Public API: additive `dev.moq:moq-ui` Android artifact. Wire: none.

## Required

- [Bind moq-watch and moq-publish through moq-ffi and wrappers](/quest/0.22.x-later/mobile-sdk/ffi-watch-publish.md) - supplies the Kotlin `watch` and `publish` APIs
- [Android capture rotation](/quest/0.22.x-later/android-capture-rotation.md) - supplies the display-rotation setter used by `MoqPublisher`
- [Android screen capture](/quest/0.22.x-later/android-screen-capture.md) - supplies the `MediaProjection` screen-share path
