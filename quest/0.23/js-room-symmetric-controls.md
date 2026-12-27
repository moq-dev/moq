# [S] Redesign @moq/room Local and Member controls in 0.23

## Goal

In `0.23`, deliver the `@moq/room` local publishing and remote member control capabilities reverted from `0.22` (`#14509` and `#14389`) with a symmetric, properly nested API:

1. **`LocalProps` symmetry**: support configurable `constraints` (accepting plain `boolean`, constraints object, or `GetterInit`), `renditions`, and `onDemand` consistently across both `camera` and `screen` (without hardcoding `camera` 720p/360p or reserving tracks in an incomplete blacklist that misses `"stats.json"`).
2. **`Member` nesting & stereo pan**: nest remote playback controls cleanly under `video` / `audio` (or delegate directly to `member.player`) instead of flattening `visible`, `target`, and `pan` at top level beside `canvas` and `player`, and guard `Audio.Emitter` pan clamping against non-finite (`NaN`/`Infinity`) inputs.

Non-goals: keeping flat top-level `Member` control duplicates in `0.23` or changing wire formats.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14509` and `#14389` in `0/` (`/quest/0/revert-js-unreleased-apis.md`) and redesign cleanly in `0.23`.

Design constraints learned from the reverted `0.22` attempts:

- Mirror `Publish.Source.ScreenProps` / `CameraProps` signal types cleanly (including plain `boolean` and `GetterInit` consistently across `LocalProps`), and reject reserved track names via one shared list (including `"stats.json"` when `stats` is enabled).
- Avoid inline `import("@moq/publish").Video.*` namespace collisions in `js/room/api/index.api.md`.
- In `js/watch/src/audio/emitter.ts`, guard `clampPan` with `Number.isFinite(value) ? Math.max(-1, Math.min(1, value)) : 0` so `NaN` cannot throw from `StereoPannerNode` or `linearRampToValueAtTime`.
- Follow `AGENTS.md` API nesting: keep `Member` thin (`member.player`) or nest `video: { canvas, visible, target }` / `audio: { muted, volume, pan }` cleanly.

Validation:

- Run `just js fast room`, `just js fast watch`, `just js check`, `just js test`, and `quest gate just ci`.

Public API: breaking in `0.23` (`@moq/room` `Local` / `Member`, `@moq/watch` `Audio.Emitter` pan). Wire: none.

## Related

- [Revert unreleased JS SDK APIs](/quest/0/revert-js-unreleased-apis.md) - reverts `#14509` and `#14389` before `0.22` release
- [Make 0.22.x telemetry fields required in @moq/watch, @moq/publish, and @moq/room](/quest/0.23/js-telemetry-fields-required.md) - `0.23` `@moq/room` API cleanup
