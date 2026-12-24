# [S] Clean up 0.22.x JS additive optional shims (routes, thumbnail skipped, watch mode)

## Goal

Remove the remaining `0.22.x` additive shims across `@moq/net`, `@moq/hang/catalog`, and `@moq/watch`: make `Origin.Reader.routes` required, make `Catalog.Skipped.thumbnail` required (matching Rust), make `PlayerInput.mode`, `PlayerInput.speed`, `PlayerInput.archive`, `PlayerOutput.broadcast`, `<moq-watch>`'s `out.broadcast` and `SyncInput.mode` required, add `mode` and `speed` to `<moq-watch>`'s `observedAttributes` and `el.controls`, add `archive` to `observedAttributes`, and delete the `MutationObserver` workaround on `<moq-watch>`.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit): ✅ keep DVR `mode` + `seek` ([moq-dev/moq#12103](https://github.com/moq-dev/moq/pull/12103), [moq-dev/moq#12361](https://github.com/moq-dev/moq/pull/12361)) and `Origin.Reader.routes` ([moq-dev/moq#12284](https://github.com/moq-dev/moq/pull/12284)) and `Catalog.Skipped.thumbnail` ([moq-dev/moq#11875](https://github.com/moq-dev/moq/pull/11875)) in `0.22.x`, and clean up their additive optional shims here in `0.23` (rejected: reverting DVR `mode` + `seek` out of `0.22.x`; leaving these shims untracked).

Steps:
- `js/net/src/origin.ts`: change `Origin.Reader.routes?(...)` to required `routes(...)`.
- `js/hang/src/catalog/root.ts`: change `Skipped.thumbnail?: Record<string, number>` to required `thumbnail: Record<string, number>` (matching `rs/hang/src/catalog/skipped.rs`).
- `js/watch/src/{player,sync,element}.ts`: make `PlayerInput.mode`, `PlayerInput.speed`, `PlayerInput.archive`, `PlayerOutput.broadcast`, the element's `out.broadcast` and `SyncInput.mode` required, add `"mode"`, `"speed"` and `"archive"` to `<moq-watch>`'s `observedAttributes`, expose `controls.mode` and `controls.speed`, and delete the `MutationObserver` shim added in `#12103`.
- Regenerate `js/{net,hang,watch}/api/*.api.md` and mark PR with `!` and migration notes under `## Impact`.

Public API: breaking in `@moq/net`, `@moq/hang/catalog`, and `@moq/watch`. Wire: none.
