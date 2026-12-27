# [S] Drop eager @moq/watch uber-barrels in 0.23

## Goal

In `0.23`, remove the five runtime exports from `@moq/watch` measured to retain extra bytes after tree-shaking and deprecated in [the 0.22.x subpath PR](https://github.com/moq-dev/moq/pull/14473). Keep `PlayerInput`, `PlayerProps` and `PlayerOutput` available at the root. The type-only imports emitted zero JavaScript.

Non-goals: removing any root export that was not deprecated in `0.22.x` or whose removal saves zero bytes after tree-shaking; changing wire or catalog formats; replacing `@moq/libav`.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ remove in `0.23` only the root exports proven by `0.22.x` bundle measurement to add bytes after tree-shaking and deprecated there.

### Exact export mapping

- `Audio` -> `@moq/watch/audio`
- `Video` -> `@moq/watch/video`
- `Text` -> `@moq/watch/text`
- `Thumbnail` -> `@moq/watch/thumbnail` (used by `demo/web/src/index.ts:32`)
- `Player` -> `@moq/watch/player`

### Approach

1. Compare minified, code-split browser bundles using each root export with the corresponding subpath, as in the subpath PR.
2. Remove only the deprecated root exports per the mapping above, migrate all in-repo consumers (`js/room`, `demo/web`, `js/watch/src/element.ts`, interop clients, docs, and tests), and document the migration in `js/watch/MIGRATE.md` and PR `## Impact`.
3. Verify with `just check` and report before/after brotli sizes via `sh/size/bundles.ts`.

Public API: breaking in `0.23` (removes root exports deprecated in `0.22.x`). Wire: none.
