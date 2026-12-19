# [XS] Backport #12221 (shared WebGPU device fix for Chrome GPU crash on unmount) onto release

## Goal

Backport [moq-dev/moq#12221](https://github.com/moq-dev/moq/pull/12221) (`e223c25bc5`, shared WebGPU device fix preventing Chrome GPU-process crashes when a playing WebGPU `<moq-watch>` unmounts, closing [#11961](https://github.com/moq-dev/moq/issues/11961)) onto `release`, preserving the published `0.22` API and passing `just gate` and `just api-diff`.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12232](https://github.com/moq-dev/moq/issues/12232). Placed in `0.22.0` as a `release` backport port (per [quest/README.md](/quest/README.md), matching [release-js-port-11710](/quest/0.22.0/release-js-port-11710.md)).

Verified state:
- [moq-dev/moq#12221](https://github.com/moq-dev/moq/pull/12221) (`e223c25bc5`) already merged to `main` (updating `js/video/src/webgpu.ts` and `js/video/src/renderer.ts` with no public API change).

Guidance:
- Cherry-pick/backport `e223c25bc5` (`js/video/src/webgpu.ts`, `js/video/src/renderer.ts`, and matching tests) onto `release` in a PR targeting `release`, keeping the published `0.22` API unchanged.
- Run the backport checks in `RELEASE.md` (`just gate` and `just api-diff`) locally before pushing.
- Once the `release` backport PR merges, remove this quest file in a deletion-only PR into `main` so [#12232](https://github.com/moq-dev/moq/issues/12232) closes cleanly.

Public API: none (preserves `0.22` published API). Wire: none.

## Closes

- [#12232](https://github.com/moq-dev/moq/issues/12232)
