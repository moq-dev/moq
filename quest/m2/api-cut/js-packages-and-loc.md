# [M] Cut @moq/hang/util, privatize @moq/video and @moq/stats, and fold moq-loc

## Goal

Stop publishing immature or tiny wrapper packages (`@moq/video`, `@moq/stats`, `@moq/loc`, `rs/moq-loc`) before `0.22.0` freezes them, and remove the import-time browser side effect and LGPL `@moq/libav` dependency from `@moq/hang` by cutting `@moq/hang/util`.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` of the pre-`0.22.0` API cut): ✅ cut `@moq/hang/util` into a private bundled workspace package, mark `@moq/video` and `@moq/stats` private, and fold `@moq/loc` and `rs/moq-loc` into `@moq/hang` and `moq-mux` (rejected: keeping standalone `moq-loc`; cutting `@moq/hang/util` only; keeping all current published packages as-is). `@moq/msf` and `@moq/obs` stay published per prior settled decisions ([watch-reexport-msf](/quest/m3/watch-reexport-msf.md), [cut](/quest/m3/release/cut.md)).

Scope:

1. **Cut `@moq/hang/util` (`js/hang`):**
   - Move only the browser/LGPL helper modules (`hacks.ts`, which reads `navigator.userAgent` at import time and violates `"sideEffects": false`, plus `libav.ts`, `assets.ts`, and `gesture.ts`) into a private workspace package bundled by `@moq/watch` and `@moq/publish` (following `@moq/ui`), migrating all `js/watch`, `js/publish`, and interop (`test/interop/clients/js-native/subscribe.ts:31`, `test/interop/compat/client.ts:6`) `Libav`/browser-helper imports.
   - Keep `aac.ts`, `hex.ts`, and `opus.ts` (imported by `js/hang/src/container/legacy.ts:8-10`) inside `@moq/hang` so published `@moq/hang` has zero dependency on any private package, and expose the needed AAC, Opus, and hex operations through `@moq/hang`'s existing catalog or container entry points, migrating `js/watch/src/msf.ts:110`, `js/publish/src/audio/encoder.ts:1043`, and the interop clients (`test/interop/clients/js-native/subscribe.ts:31`, `test/interop/compat/client.ts:6`) in the same cut.
   - Remove the `./util` export (`js/hang/package.json`, `js/hang/api/util.api.md`) and remove the `@moq/libav` dependency from `@moq/hang` so catalog/container-only consumers stay SSR/Node-safe and LGPL-free.
2. **Privatize `@moq/video` and `@moq/stats`:**
   - Mark `js/video/package.json` `"private": true` and bundle its 2 exports (`Renderer`, `rotateDimensions`) into `@moq/watch` and `@moq/publish` (like `@moq/ui`), updating `js/watch/api/index.api.md` and `js/publish/api/index.api.md` if re-exported symbols move.
   - Mark `js/stats/package.json` `"private": true` (avoids publishing `0.22.0` with raw `snake_case` wire fields, `NodeEvent.active: boolean`, missing `Consumer.close()`, and collision with `Hang.Stats`).
   - Remove `@moq/video` and `@moq/stats` from VitePress API doc generation, npm release scripts/checklists, `BREAKING.md` (lines 133 and 222), and `doc/setup/upgrade.md` so `0.22.0` notes never advertise unpublished packages.
3. **Fold `@moq/loc` and `rs/moq-loc`:**
   - Fold `js/loc` (113 LOC) into `@moq/hang/container` (`js/hang/src/container/loc.ts` or submodule) and delete `js/loc`.
   - Fold `rs/moq-loc` (180 LOC) into `rs/moq-mux` (its sole workspace library consumer alongside `libmoq` and fuzz targets; mark `Frame` `#[non_exhaustive]` while moving it), update `rs/libmoq`, `rs/moq-mux`, fuzz targets, root `Cargo.toml`, `nix/Cargo.nix`, and delete `rs/moq-loc`.

Public API: breaking in `@moq/hang`, `@moq/watch`, `@moq/publish`, and `moq-mux`; stops publishing `moq-loc`, `@moq/loc`, `@moq/video`, and `@moq/stats` (list replacements in `## Impact` for `MIGRATE.md` and [retired-names](/quest/m3/release/retired-names.md)). Wire: none.

## Related

- [Retired package names](/quest/m3/release/retired-names.md) - publishes crates.io pointer patch for `moq-loc` and npm deprecation for `@moq/loc` after `0.22.0` ships
- [Release cut](/quest/m3/release/cut.md) - drops `@moq/video` and `@moq/stats` from the npm `0.0.0` trusted-publisher list once this lands
