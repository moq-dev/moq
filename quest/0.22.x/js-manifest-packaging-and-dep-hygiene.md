# [S] Harden @moq/* manifest ranges, sideEffects/exports checks, and @moq/clock dual-copy safety

## Goal

Close manifest, packaging, and multi-copy runtime stability gaps across the published `@moq/*` npm packages in `0.22.x`:
1. Fix `@moq/net`'s inconsistent `"@moq/signals": "workspace:*"` specifier and enforce `"workspace:^"` across all published packages in `js/common/package.ts`.
2. Make `@moq/clock`'s realm-wide ambient clock slot safe against accidental dual-copy resolution in consumer `node_modules` (matching `@moq/signals`'s `Symbol.for` pattern).
3. Verify every rewritten `sideEffects` and `exports` entry in `js/common/package.ts` points to an existing file in `dist/`, and run `publint` on `@moq/libav`'s materialized `dist/` manifest (which bypasses `js/common/package.ts`).

Non-goals:
- Adding npm `"engines"` fields (already tracked in [moq-dev/moq#14340](https://github.com/moq-dev/moq/pull/14340)).
- Replacing `@moq/libav` with Rust/WASM decoders (tracked in [Replace libav with kodecs-wasm](/quest/0.24/replace-libav-with-kodecs-wasm.md)).
- Removing eager barrels from `@moq/watch` (tracked in [Drop eager barrels in @moq/watch](/quest/0.23/watch-drop-eager-barrels.md)).

## Plan

### Verified issues on `main`

1. **Workspace dependency specifier drift in `@moq/net`**:
   - `js/net/package.json:24` declares `"@moq/signals": "workspace:*"` while every other workspace package uses `"workspace:^"`. Although `js/common/package.ts:89` rewrites every `workspace:` specifier to `^${workspacePkg.version}` at package time, the manifest is inconsistent and would pin an exact version if consumed by tooling that honors `workspace:*` literally.
2. **Module-local ambient clock state in `@moq/clock`**:
   - Whereas `js/signals/src/index.ts:18-21` carefully uses `Symbol.for("@moq/signals")` and `Symbol.for("@moq/signals.getter")` so two copies of `@moq/signals` in a consumer's dependency tree interoperate, `js/clock/src/ambient.ts:4` stores the active realm clock in a plain module-local `let current = { backend: host, active: true }`.
   - Because every `@moq/*` package depends on `@moq/clock` via `dependencies` (not `peerDependencies`), a consumer lockfile or mixed minor version that installs two copies of `@moq/clock` silently splits `Clock.install(...)` / `Manual` clock state across the two copies.
3. **Unverified `sideEffects` rewrites and `@moq/libav` bypassing `publint`**:
   - `js/common/package.ts:55-57` rewrites `pkg.sideEffects` (`./src/*.ts` -> `./*.js`) without asserting that every rewritten path exists in `dist/` (a renamed or removed custom-element entrypoint would silently leave a dead `sideEffects` glob/path).
   - `js/libav/package.nix:149-151` generates `@moq/libav`'s `dist/package.json` via `jq` instead of `js/common/package.ts`, so `publint` never validates `@moq/libav`'s packaged `exports` (`./index.d.ts`, `./libav-opus-aac-af.mjs`) or manifest fields.
   - Exact third-party pins (`"@libav.js/types": "6.10.9"` in `js/libav/package.json:25` and `"media-captions": "0.0.18"` in `js/watch/package.json`) should be checked/documented (note `package.nix:27` intentionally syncs `@libav.js/types` to `libav.js` `6.10.9.0`, and `media-captions` is `0.0.x` where `^` equals exact).

### Implementation steps

1. **Normalize workspace specifiers and tighten `js/common/package.ts` checks**:
   - Change `"@moq/signals": "workspace:*"` to `"workspace:^"` in `js/net/package.json:24`.
   - In `js/common/package.ts:78-92`, fail packaging if a non-private package uses `"workspace:*"` (or any specifier other than `"workspace:^"`) for a published `@moq/*` dependency.
   - In `js/common/package.ts:55-57`, verify that every rewritten non-glob path in `pkg.sideEffects` exists in `dist/` (failing build if stale) alongside `publint`.
   - Add a `publint` validation step to `js/libav`'s build/check path (running against `js/libav/dist` once materialized) so `@moq/libav` receives the same manifest/export lint checks as every other published package.
2. **Make `@moq/clock`'s ambient clock slot dual-copy-safe (per `## Waiting`)**:
   - Store the realm's active clock stack on `globalThis[Symbol.for("@moq/clock.ambient.v1")]` (with `host` fallback) in `js/clock/src/ambient.ts`, and add a test verifying two independently imported module instances share `install()` / `backend()` state cleanly.
3. **Verify**:
   - Run `just check` and `just api-diff --deny` (strictly additive / non-breaking under `phase = "additive"`).

Public API: none (runtime dual-copy hardening + packaging checks; moving `@moq/signals` / `@moq/clock` to `peerDependencies` would be breaking in `0.23` if selected in `## Waiting`). Wire: none.

## Waiting

- Maintainer: How should `@moq/*` packages protect consumers against duplicate `@moq/signals` and `@moq/clock` copies in `node_modules`?
  1. Dependencies + dual-copy-safe globalThis slot (Recommended) - keep `@moq/signals` and `@moq/clock` in `dependencies` (zero-friction installs without peer-dep warnings) and make `@moq/clock`'s realm clock slot dual-copy-safe via `Symbol.for` on `globalThis` (matching `@moq/signals`'s `Symbol.for` brands).
  2. Move to peerDependencies in 0.23 - move `@moq/signals` and `@moq/clock` to `peerDependencies` in `0.23` (breaking) so package managers enforce a single copy across all `@moq/*` packages.
  3. Keep module-local state - keep current `dependencies` and module-local `@moq/clock` state, relying on `^0.22.x` lockfile deduplication alone.

## Related

- [Pin versions from one source and align -wip ALPNs](/quest/0.22.x/single-source-pinning-and-wip-alpn.md) - sibling version/manifest single-source hygiene
- [Drop eager barrels in @moq/watch](/quest/0.23/watch-drop-eager-barrels.md) - companion `@moq/watch` subpath & bundle cleanup
- [Replace libav with kodecs-wasm](/quest/0.24/replace-libav-with-kodecs-wasm.md) - future replacement for `@moq/libav`
