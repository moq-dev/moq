# [S] Revert @moq/obs bitrateBps to bitrate and remove @moq/signals/react

## Goal

`@moq/obs` names its bits-per-second config fields `bitrate` (matching every other Rust and JS API in MoQ), and `@moq/signals` drops `@moq/signals/react` and its React peer/dev dependencies so the package is completely framework-free.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan` relitigation of [moq-dev/moq#9921](https://github.com/moq-dev/moq/pull/9921) and [moq-dev/moq#8446](https://github.com/moq-dev/moq/pull/8446)):

- ✅ Rename `@moq/obs` `Config.{video,audio}.bitrateBps` back to `bitrate` in bits per second (rejected: keeping `bitrateBps`). `@moq/obs` has never been published to npm and no `moq.pro` caller passes `video.bitrate` or `audio.bitrate`.
- ✅ Remove `@moq/signals/react` (and keep `@moq/signals/dom` and `@moq/signals/solid` removed) so `@moq/signals` carries no framework adapters or React dependencies; apps keep their own ~20-50 line framework/DOM glue (rejected: restoring `@moq/signals/dom` or `@moq/signals/solid`; keeping `@moq/signals/react`).

Caused by: [moq-dev/moq#9921](https://github.com/moq-dev/moq/pull/9921) introduced `bitrateBps` in `@moq/obs` and left `@moq/signals/react` as the sole remaining framework subpath.

Changes:

1. **`js/obs/src/obs.ts`, tests, docs, and `js/obs/api/index.api.md`:**
   - Rename `Config.video.bitrateBps` and `Config.audio.bitrateBps` to `bitrate` (in bits per second, rounded to whole kbps for OBS).
   - Remove the `bitrate?: never` guard and runtime `bitrate` rejection added in `#9921`.
   - Enforce sensible minimum bps floors (`video.bitrate >= 10_000` bps and `audio.bitrate >= 6_000` bps, throwing `RangeError` below those) so common unpublished pre-`#9921` kbps values like `6000` (video) or `128` (audio) fail loudly instead of streaming at 1/1000 rate; document plainly in the PR Impact section that very high kbps values (e.g. `12000` for 12 Mbps video) cannot be distinguished from low bps and any pre-`#9921` `main` caller must pass bits per second.
   - Regenerate `@moq/obs` API report.
2. **`js/signals/`:**
   - Delete `js/signals/src/react.ts`, `js/signals/src/react.test.ts`, and `js/signals/api/react.api.md`.
   - Remove `"./react"` from `js/signals/package.json` `exports`, and remove `peerDependencies` / `peerDependenciesMeta` (`react`) plus `react`, `react-dom`, `@types/react`, `@types/react-dom` from `devDependencies` (refreshing `bun.lock`).
   - Update `js/signals/README.md`, `doc/lib/js/signals.md`, and stale comments in `js/{watch,publish}/vite.config.ts`.

Public API: breaking in `@moq/obs` (unpublished) and `@moq/signals`. Wire: none.
