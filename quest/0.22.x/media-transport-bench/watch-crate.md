# [L] Extract reusable rs/moq-watch synced player crate

## Goal

`rs/moq-watch` provides a reusable native broadcast player (broadcast following, catalog parsing, shared A/V sync clock and arrival jitter estimation, GOP-aware encoded video retention, ABR rendition selection, video decode to `moq_video::Frame`, and audio playout through `moq-audio` or headless PCM pull), mirroring `@moq/watch`, and `moq play` in `rs/moq-cli` becomes a thin window and CLI shell over it. Non-goals: UI widgets, window management inside `moq-watch`, or wire changes.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ extract a reusable `rs/moq-watch` crate shared by `moq-cli` and `moq-ffi`, mirroring `@moq/watch` in JS (rejected: embedding the player engine inside `rs/moq-ffi` while leaving `rs/moq-cli/src/play/` duplicated).

Decided 2026-12-17 (maintainer, `/quest-plan` on [media-transport-bench](/quest/0.22.x/media-transport-bench/README.md)): ✅ move this quest from `0.24/mobile-sdk/` into `0.22.x/media-transport-bench/` (purely additive, keeping `quest/0.24/mobile-sdk/ffi-watch-publish.md` depending on it) and ensure `Player`'s handle-based output surface works without `wgpu`/`winit`/`cpal` so headless file playout (`moq play --output-video/--output-audio`) and `moq-ffi` share the exact same no-callback handle API (rejected: keeping `watch-crate.md` in `0.24`; adding a separate callback-style `Output` trait or a `moq_watch::Sync` type that would shadow `std::marker::Sync`).

- Move the broadcast following, catalog tracking, GOP-aware encoded video retention (`buffer.rs`), rendition viewport/orientation/preference selection, shared `moq_mux::Sync` wiring (reusing the existing public `moq_mux::sync` presentation clock rather than defining a new `Sync` type), and media lifecycle loop out of `rs/moq-cli/src/play/` into `rs/moq-watch`.
- Reuse `moq-audio`'s extracted playout placement type (from `#11030`) and `playback::Engine`, and consume the per-track video delay target from `moq-video`, so native audio and video follow `doc/concept/audio-jitter.md` with one implementation.
- Add new bandwidth-claim ABR rendition selection (following connection receive estimates, mirroring `@moq/watch`, since `moq play` does not have bandwidth-driven ABR yet).
- Expose a clean handle-based API (`Player`, `Config`, reactive/watchable status, catalog, stats/metrics, pause, mute, volume, delay, viewport target, decoded `moq_video::Frame` output with presentation timestamps, and headless PCM audio pull alongside device playout) following `AGENTS.md` (single lifecycle enum, no callbacks, `#[non_exhaustive]` configs, zero third-party types in public signatures, and no `wgpu`/`winit`/`cpal` requirement for headless consumption).
- Keep `winit`/`wgpu` windowing in `rs/moq-cli/src/play/` and verify `moq play` behavior and existing play tests pass without regression.
- Add unit tests covering broadcast restart following, ABR rendition switching on viewport/bandwidth changes, A/V sync under mocked `kio` clocks, headless frame/PCM pull, and clean shutdown.

Public API: new `moq-watch` crate (additive). Wire: none.

## Related

- [Native audio playout is a library](/doc/lib/rs/moq-audio.md) - provides the shared audio placement type `moq-watch` uses
- [moq-dev/bench#4](https://github.com/moq-dev/bench/issues/4) - native MoQ benchmark adapters consuming `moq-watch` via `moq play`
