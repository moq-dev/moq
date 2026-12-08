# [L] Extract reusable rs/moq-publish capture and publisher crate

## Goal

`rs/moq-publish` provides a reusable native broadcast publisher (camera, screen, and microphone capture, display rotation updates, single or simulcast video encoding with connection bandwidth allocation, on-demand audio buffering with DTX, and AEC wiring from a player's `playback::Engine::canceller()`), mirroring `@moq/publish`, and `moq import capture` in `rs/moq-cli` becomes a thin CLI shell over it. Non-goals: UI chrome, platform-native codec stacks beside Rust, or wire changes.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ extract a reusable `rs/moq-publish` crate shared by `moq-cli` and `moq-ffi`, mirroring `@moq/publish` in JS (rejected: embedding capture/publish orchestration inside `rs/moq-ffi` alone).

- Extract capture-to-broadcast orchestration out of `rs/moq-cli/src/import/capture.rs` into `rs/moq-publish`, exposing `Broadcast`, `Config`, device/source handles, mute/visible/idle toggles, rotation setter, simulcast video encoder registration, and `stats` / `echo` reporting hooks.
- Wire `moq_audio::playback::Engine::canceller()` cleanly into microphone capture so bidirectional calls and conferencing apps get Sonora AEC3/NS/AGC2 out of the box.
- Keep capture behind an opt-in `capture` Cargo feature (matching `moq-video` and `moq-audio`) so headless/synthetic-frame publishers do not pull platform capture dependencies.
- Keep `rs/moq-cli/src/import/capture.rs` as a thin CLI adapter over `moq-publish` and verify existing capture tests pass.
- Add unit tests covering synthetic frame/PCM publishing, simulcast bandwidth allocation, mute/unmute without track teardown, and clean finish.

Public API: new `moq-publish` crate (additive). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10868](https://github.com/moq-dev/moq/pull/10868) and [moq-dev/moq#10978](https://github.com/moq-dev/moq/pull/10978) merge Android and iOS capture into `moq-video`. Check: both PRs are merged.

## Related

- [Android capture rotation](/quest/0.22.x-later/android-capture-rotation.md) - display-rotation setter wired through `moq-publish`
- [Android screen capture](/quest/0.22.x-later/android-screen-capture.md) - MediaProjection screen source wired through `moq-publish`
- [iOS capture](/quest/m3/mobile-capture-ios.md) - AVFoundation and ReplayKit sources in `moq-video`
- [Android capture](/quest/m3/mobile-capture-android.md) - Camera2 and MediaCodec surface input in `moq-video`
