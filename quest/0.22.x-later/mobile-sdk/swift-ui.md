# [L] Ship opt-in MoqUI SwiftUI, UIKit, and AppKit player and publisher views

## Goal

`swift/Package.swift` and the release packaging template (`swift/Package.swift.template` via `sh/swift/package.sh`) export an opt-in `MoqUI` library product providing drop-in `MoqPlayerView` and `MoqPublishView` components (SwiftUI everywhere, plus UIKit on iOS and AppKit on macOS, and optional lightweight controls) over `Moq`'s `Watch` and `Publish` layers, so an iOS or macOS app can embed MoQ playback and camera publishing in a few lines while core `Moq` stays headless and UI-framework-free. Non-goals: reimplementing codecs or A/V sync in Swift, third-party UI dependencies, or watchOS/tvOS targets.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ ship SwiftUI/UIKit/AppKit views in an opt-in `MoqUI` companion product rather than inside core `Moq` (rejected: pulling UI frameworks into headless `Moq`; rewriting the player engine in Swift).

- Add `MoqUI` in `swift/Sources/MoqUI/` as a separate SPM library product depending on `Moq`, and update both `swift/Package.swift` and `swift/Package.swift.template` (plus `sh/swift/package.sh`) so published `moq-dev/moq-swift` releases export `MoqUI`.
- `MoqPlayerView`: renders decoded `CVPixelBuffer` frames zero-copy via `AVSampleBufferDisplayLayer` (or Metal), feeds view bounds and scale to `Watch.Player` for ABR and orientation matching, configures `AVAudioSession` cleanly on iOS for playback/voice-chat, and handles foreground/background lifecycle transitions without stalling or leaking.
- `MoqPublishView`: shows local camera preview, wires device orientation changes into `Publish.Broadcast`'s rotation setter, exposes camera flip, mute, and ReplayKit screen-share hooks, and links `MoqPlayerView`'s AEC canceller when both are active.
- Add an optional minimal controls overlay (`MoqPlayerControls` / `MoqPublishControls`: play/pause, mute, rendition picker, status/latency badge) mirroring `<moq-watch-ui>` and `<moq-publish-ui>` and matching `kt/moq-ui`'s exact view and control names, with no third-party dependencies.
- Verify with Swift build/unit tests on macOS and iOS simulator, `sh/swift/package.sh` manifest verification, plus a runnable sample view checked on device.

Public API: additive `MoqUI` Swift package product. Wire: none.

## Hosts

- macos - iOS and macOS SwiftUI/UIKit compilation and simulator verification

## Required

- [Bind moq-watch and moq-publish through moq-ffi and wrappers](/quest/0.22.x-later/mobile-sdk/ffi-watch-publish.md) - supplies the Swift `Watch` and `Publish` APIs
