# [S] Redesign @moq/watch bundle split and @moq/publish source errors in 0.23

## Goal

In `0.23`, deliver the two JS ergonomics/bundle improvements reverted from `0.22` (`#14473` and `#14494`'s `cameraError`) cleanly without `additive`-phase deprecation baggage:

1. **`@moq/watch` bundle split**: make an audio-only consumer genuinely exclude video/text/thumbnail/MSF/archive code *without* needing root imports (`Broadcast`, `Sync`, `assets`) and without turning `Player`/`MoqWatch` property reads into hidden side-effectful getters or breaking DVR lazy loading.
2. **`@moq/publish` source & encoder errors**: replace the ad-hoc top-level `cameraError` property with one consistent error surface under `out` covering camera, microphone, screen, file, and post-live capture/encode failures uniformly.

Non-goals: keeping 10 fragmented `@moq/watch` entrypoints when fewer clean entrypoints achieve real tree-shaking, or adding new wire formats.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14473` and `#14494`'s `cameraError` in `0/` (`/quest/0/revert-js-unreleased-apis.md`), drop `/quest/0.23/watch-drop-eager-barrels.md`, and redesign both surfaces cleanly in `0.23`.

Design constraints learned from the reverted `0.22` attempts:

1. **`@moq/watch` bundle split**:
   - Measure actual Brotli savings first: `#14473` added 10 entrypoints for only 11 KB (7.6%) on audio-only and 639 B (0.2%) on `<moq-watch>` because `Player` still statically imported `Video` and `Text`, DVR read `this.video.exhausted` eagerly (`player.ts:396`), and audio-only consumers still had to import `Broadcast`/`Sync`/`assets` from the root.
   - Export `Broadcast`, `Sync`, and `assets` from a lightweight core entrypoint (or keep root lean by moving optional heavy adapters out), avoid side-effectful lazy getters on `Player`/`MoqWatch`, keep `gpu.probe()` raced against `effect.abort` per `#14318`, and gate any new entrypoint on a real measured size win.
2. **`@moq/publish` error reporting**:
   - Do not expose a single-source top-level `el.cameraError` field. Nest source and encoder failures coherently under `out` (e.g. `sources.{video,audio}.out.error` / unified `out.error` alongside `Video.Encoder.out.error` and `Audio.Encoder.out.error`) so camera, mic, screen (including insecure-context failures), file, and post-live failures all surface through one predictable shape.

Validation:

- Run `just js check`, `just js test`, `sh/size/bundles.ts` before/after comparison, and `quest gate just ci`.

Public API: breaking in `0.23` (`@moq/watch` entrypoints and `@moq/publish` `out` error surface). Wire: none.

## Related

- [Revert unreleased JS SDK APIs](/quest/0/revert-js-unreleased-apis.md) - reverts `#14473` and `#14494` `cameraError` before `0.22` release
