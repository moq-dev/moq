# [L] Extract reusable rs/moq-watch synced player crate

## Goal

`rs/moq-watch` provides a reusable native broadcast player (broadcast following, catalog parsing, shared A/V sync clock and arrival jitter estimation, ABR rendition selection, video decode to `moq_video::Frame`, and audio playout through `moq-audio`), mirroring `@moq/watch`, and `moq play` in `rs/moq-cli` becomes a thin window and CLI shell over it. Non-goals: UI widgets, window management inside `moq-watch`, or wire changes.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ extract a reusable `rs/moq-watch` crate shared by `moq-cli` and `moq-ffi`, mirroring `@moq/watch` in JS (rejected: embedding the player engine inside `rs/moq-ffi` while leaving `rs/moq-cli/src/play/` duplicated).

- Move the broadcast following, rendition selection (viewport/orientation/preference plus bandwidth claims), shared `Sync` clock, video arrival delay estimator, and media lifecycle loop out of `rs/moq-cli/src/play/` into `rs/moq-watch`.
- Reuse `moq-audio`'s extracted playout placement type (from `#11030`) and `playback::Engine` so native audio follows `doc/concept/audio-jitter.md` with one implementation.
- Expose a clean handle-based API (`Player`, `Config`, reactive/watchable status, catalog, stats, pause, mute, volume, delay, viewport target, and video frame output) following `AGENTS.md` (single lifecycle enum, no callbacks, `#[non_exhaustive]` configs).
- Keep `winit`/`wgpu` windowing in `rs/moq-cli/src/play/` and verify `moq play` behavior and existing play tests pass without regression.
- Add unit tests covering broadcast restart following, ABR rendition switching on viewport/bandwidth changes, A/V sync under mocked `kio` clocks, and clean shutdown.

Public API: new `moq-watch` crate (additive). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#11030](https://github.com/moq-dev/moq/pull/11030) merges native audio playout into `moq-audio`. Check: PR #11030 is merged.

## Related

- [Native audio playout is a library](/quest/m3/audio-playout-library.md) - provides the shared audio placement type `moq-watch` uses
