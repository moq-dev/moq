# [S] Drop eager @moq/watch uber-barrels in 0.23

## Goal

In `0.23`, remove whichever `@moq/watch` root exports (`js/watch/src/index.ts`: `Audio`, `Video`, `Text`, `Thumbnail`, and/or `Player` / `PlayerInput` / `PlayerProps` / `PlayerOutput`) were measured to retain post-tree-shaking byte overhead and marked `@deprecated` during [watch-lazy-subpaths](/quest/0.22.x/watch-lazy-subpaths.md). (If `0.22.x` proved zero root-barrel overhead after tree-shaking, `watch-lazy-subpaths` retires this quest without breaking `import * as Watch from "@moq/watch"`.)

Non-goals: removing any root export that was not deprecated in `0.22.x` or whose removal saves zero bytes after tree-shaking; changing wire or catalog formats; replacing `@moq/libav`.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ remove in `0.23` only the root exports proven by `0.22.x` bundle measurement to add bytes after tree-shaking and deprecated there.

### Exact export mapping (when deprecated in `0.22.x`)

- `Audio` -> `@moq/watch/audio`
- `Video` -> `@moq/watch/video`
- `Text` -> `@moq/watch/text`
- `Thumbnail` -> `@moq/watch/thumbnail` (used by `demo/web/src/index.ts:32`)
- `Player`, `PlayerInput`, `PlayerProps`, `PlayerOutput` -> `@moq/watch/player`
- Convenience package re-exports (`Clock`, `Hang`, `Msf`, `Net`, `Signals`): drop only those measured to pull transitive bytes and deprecated in `0.22.x`, so consumers import `@moq/clock`, `@moq/hang`, `@moq/msf`, `@moq/net`, `@moq/signals` directly.

### Approach

1. Confirm the deprecated export list recorded by [watch-lazy-subpaths](/quest/0.22.x/watch-lazy-subpaths.md) against current `sh/size/bundles.ts` output.
2. Remove only the deprecated root exports per the mapping above, migrate all in-repo consumers (`js/room`, `demo/web`, `js/watch/src/element.ts`, interop clients, docs, and tests), and document the migration in `js/watch/MIGRATE.md` and PR `## Impact`.
3. Verify with `just check` and report before/after brotli sizes via `sh/size/bundles.ts`.

Public API: breaking in `0.23` if landed (removes root exports deprecated in `0.22.x`; retired in `0.22.x` if tree-shaking proves zero root-barrel overhead). Wire: none.

## Required

- [Lazy-load WebGPU/Player pipelines and add tree-shakeable @moq/watch subpaths](/quest/0.22.x/watch-lazy-subpaths.md) - introduces the subpath exports, measures root-barrel overhead, and deprecates only costly exports first
