# [L] Extract reusable rs/moq-publish capture and publisher crate

## Goal

`rs/moq-publish` provides a reusable native broadcast publisher (camera, screen, and microphone capture, display rotation updates, single or simulcast video encoding with connection bandwidth allocation, on-demand audio buffering with DTX, and AEC wiring from a player's `playback::Engine::canceller()`), mirroring `@moq/publish`, and `Publish::capture` in `rs/moq-cli/src/publish.rs` becomes a thin CLI shell over it. Non-goals: UI chrome, platform-native codec stacks beside Rust, or wire changes.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ extract a reusable `rs/moq-publish` crate shared by `moq-cli` and `moq-ffi`, mirroring `@moq/publish` in JS (rejected: embedding capture/publish orchestration inside `rs/moq-ffi` alone).

- Extract existing capture-to-broadcast wiring out of `rs/moq-cli/src/publish.rs` (`Publish::capture` / `capture`) into `rs/moq-publish`, exposing `Broadcast`, `Config`, device/source handles, mute/visible/idle toggles, and `stats` / `feedback` reporting hooks.
- Build the new capabilities that `moq-cli` does not have yet directly in `rs/moq-publish`: multi-rendition simulcast video encoder registration following connection bandwidth allocation, a display-rotation setter wired into catalog `rotation` updates, and `moq_audio::playback::Engine::canceller()` wiring into microphone capture for full-duplex Sonora AEC3/NS/AGC2.
- Keep capture behind an opt-in `capture` Cargo feature (matching `moq-video` and `moq-audio`) so headless/synthetic-frame publishers do not pull platform capture dependencies.
- Keep `rs/moq-cli/src/publish.rs`'s capture path as a thin CLI adapter over `moq-publish` and verify existing capture tests pass.
- Add unit tests covering synthetic frame/PCM publishing, simulcast bandwidth allocation, mute/unmute without track teardown, and clean finish.

Decided 2026-12-27 (maintainer, `/quest-plan` roadmap refocus): ✅ drop the `Required` gate on [Android capture](/quest/0.24/mobile-capture-android.md) so `rs/moq-publish` and headless `py/`/`cpp/` (`moq-dev/obs`) watch/publish work are not blocked on Android Camera2/MediaProjection and frozen Kotlin SDK device proof (Android capture plugs into `moq-video` independently).

Public API: new `moq-publish` crate (additive). Wire: none.

## Related

- [Android capture](/quest/0.24/mobile-capture-android.md) - Camera2 and MediaCodec surface input in `moq-video` (independent; does not block desktop/headless `moq-publish`)
