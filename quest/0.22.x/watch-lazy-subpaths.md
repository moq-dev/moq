# [M] Lazy-load WebGPU/Player pipelines and add tree-shakeable @moq/watch subpaths

## Goal

Eliminate eager video, caption, archive, and MSF bundle bloat for audio-only and selective `@moq/watch` consumers by dynamically importing `@moq/video`'s WebGPU backend (and lazy-initializing unused `Player` pipelines), adding additive tree-shakeable subpath exports (`@moq/watch/audio`, `@moq/watch/video`, `@moq/watch/text`, `@moq/watch/thumbnail`, `@moq/watch/player`), and, only if post-tree-shaking measurements show root-barrel overhead, deprecating the specific root exports (including `Player` if affected) that still pull extra bytes for removal in `0.23`.

Non-goals: re-implementing `media-captions` lazy loading (already implemented via `await import("./captions.ts")` at `js/watch/src/text/renderer.ts:374, 539` and tested by `js/watch/src/text/lazy.test.ts`); deprecating root `@moq/watch` exports if tree-shaking already eliminates unused namespaces with zero byte cost; breaking existing `@moq/watch` root imports in `0.22.x` (handled in [Drop eager @moq/watch uber-barrels in 0.23](/quest/0.23/watch-drop-eager-barrels.md) if deprecated); replacing `@moq/libav` (owned by [Replace @moq/libav with pure-Rust kodecs-opus and kodecs-aac WASM](/quest/0.24/replace-libav-with-kodecs-wasm.md)); changing hand-written `js/net` (tracked separately in [audit-cost](/quest/0.24/audit-cost.md) after [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782) retired `rust2-wasm`).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ lazy-load the WebGPU renderer and unused `Player` pipelines inside `@moq/watch` and add additive tree-shakeable subpaths (`@moq/watch/audio`, `@moq/watch/video`, `@moq/watch/text`, `@moq/watch/thumbnail`, `@moq/watch/player`) in `0.22.x`, deprecating only root exports proven by bundle measurement to add bytes after tree-shaking (rejected: internal lazy-imports only without subpath exports; dropping `@moq/watch` uber-barrels immediately in `0.22.x`; deprecating root exports without measuring tree-shaking first).

### Verified baseline

- `js/watch/src/player.ts:195-265` unconditionally constructs `Video.Source`, `Video.Decoder`, `Video.Renderer` (pulling `@moq/video`'s WebGPU + Canvas2D backends), `Text.Source`, `Text.Renderer`, `Rewind` (archive DVR), and `Msf`, while `js/watch/src/index.ts:9-34` re-exports all namespaces (`Audio`, `Video`, `Text`, `Thumbnail`) and `Player` (`export * from "./player.ts"`).
- `js/watch/package.json` already narrows `sideEffects` to the element entrypoints, so ES module tree-shaking may already drop unused root exports once lazy WebGPU/`Player` and subpath entrypoints land.
- `media-captions` is already dynamically imported via `js/watch/src/text/captions.ts` (`js/watch/src/text/renderer.ts:374, 539`, verified by `js/watch/src/text/lazy.test.ts`) and marked external in `js/watch/vite.config.ts:31`; do not duplicate that work.

### Implementation

1. Measure the current `@moq/watch` dist build and a real Rollup/Vite/esbuild tree-shaken audio-only consumer importing from `@moq/watch` vs `@moq/watch/audio` (`sh/size/bundles.ts` + Vite bundle inspection) to record exact baseline bytes per module (`@moq/video` WebGPU/Canvas2D, `text/`, `archive.ts`, `msf.ts`, `thumbnail.ts`, `player.ts`).
2. Dynamically import `@moq/video`'s WebGPU backend (`js/video/src/webgpu.ts`) only when a video canvas selects WebGPU, and avoid constructing/importing unused `Video`/`Text`/`Rewind`/`Msf` modules in audio-only compositions.
3. Add subpath entrypoints to `js/watch/package.json` and `js/watch/vite.config.ts`: `./audio`, `./video`, `./text`, `./thumbnail`, and `./player`, ensuring `@moq/watch/audio` imports zero video, caption, thumbnail, archive/rewind, or MSF modules.
4. Add a unit/build-graph check in `js/watch/` (following `js/watch/src/text/lazy.test.ts` and `js/publish/bundle.ts` adapted for `@moq/watch`'s externals) verifying that `./audio`'s emitted chunk graph reaches neither `@moq/video`, `text/captions.ts`, `archive.ts`, nor `@moq/msf`.
5. Re-run the root-vs-subpath tree-shaking comparison from step 1. **Only for root exports that still add measurable bytes** (checking `Audio`, `Video`, `Text`, `Thumbnail`, and `Player` / `PlayerInput` / `PlayerProps` / `PlayerOutput` explicitly), add `@deprecated` pointing to the replacement subpath export while preserving full `0.22.x` backwards compatibility. If root imports add zero bytes after tree-shaking, skip all deprecations and retire [Drop eager @moq/watch uber-barrels in 0.23](/quest/0.23/watch-drop-eager-barrels.md) in the same PR.
6. Update `doc/lib/js/watch.md` and report before/after brotli sizes (`sh/size/bundles.ts` and the audio-only consumer bundle) in the PR.

Public API: additive subpath entrypoints (`@moq/watch/audio`, `/video`, `/text`, `/thumbnail`, `/player`); root exports deprecated only if measured to retain post-tree-shaking overhead. Wire: none.

## Related

- [Drop eager @moq/watch uber-barrels in 0.23](/quest/0.23/watch-drop-eager-barrels.md) - removes only root exports measured as costly and deprecated in `0.22.x` (retired inline if zero overhead)
- [Replace @moq/libav with pure-Rust kodecs-opus and kodecs-aac WASM](/quest/0.24/replace-libav-with-kodecs-wasm.md) - replaces the 2.02 MiB FFmpeg audio WASM polyfill
