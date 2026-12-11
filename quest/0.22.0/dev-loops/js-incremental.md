# [M] Incremental JS/TS builds, parallel local checks, and cached TypeDoc API checks

## Goal

Cut local `just js check` and `just js test` turnaround by 5x to 15x (from ~30 to 60 s down to ~3 to 5 s on a warm `@moq/net` edit) by preserving incremental TypeScript build info, running local workspace checks in parallel, hash-caching TypeDoc API checks by `.d.ts` output, and replacing the `uv + python` install check with a fast Bun stat path.

Non-goals: changing JS/TS runtime behavior, published bundle outputs, or `js/*/dist/` package structure; building a cross-repo JS runner here (generic parts later move into `kixel-ai/quest` via [quest-task-cache](/quest/0.22.0/quest-task-cache.md)).

## Plan

Baseline (2026-11-28 audit of `sh/js/workspace.py`, `sh/js/install.py`, `js/common/api.ts`, and `js/*/package.json`):

- `sh/js/workspace.py:171-174` uses `--sequential` locally (added in [moq-dev/moq#6256](https://github.com/moq-dev/moq/pull/6256) to share local check capacity across concurrent agent worktrees) and serializes `build` after `readonly`; on `GITHUB_ACTIONS=true`, CI uses `--parallel` for `check` and `test` and Bun's default concurrency for `build`.
- Every package's `build` script runs `rm -rf dist && tsc -b tsconfig.build.json ...`, wiping `.tsbuildinfo` on every single run (~20 s wasted rebuilding unchanged packages).
- Each published package is typechecked three times: `bun check --no-script`, `tsc -b` + `test-dts/tsconfig.json`, and `js/common/api.ts` (which copies `dist/` to `/tmp`, symlinks `node_modules`, and spawns a cold Bun + TypeDoc JS TypeScript 6 process per package even when zero `.d.ts` or dependency exports changed).
- Every `js`, `biome`, and `markdown` invocation runs `uv run --no-project python sh/js/install.py frozen`, shelling through `uv` + Python + `git ls-files` + SHA-256 hashing `bun.lock`, `flake.nix`, `flake.lock`, `js/libav/**`, and all 37 `package.json` files (which also owns rebuilding `js/libav`'s WASM output via postinstall).

Approach:

Decided 2026-12-10 (maintainer, `/quest-plan` 10x dev CPU): ✅ keep native `bun check --no-script` for typechecking (and migrate `test-dts/tsconfig.json` checks off `tsc` onto `bun check --no-script` where equivalent) and adopt `tsgo` (`@typescript/native-preview`) for the `.d.ts`/`.js` build emit pass where `bun check` does not emit declarations (rejected: keeping slow JS `tsc -b` for emit).

1. **Incremental TS builds & native emit (`bun check` + `tsgo`)**: Enable `composite: true` / persistent `.tsbuildinfo` across `js/*/tsconfig.build.json`, remove `rm -rf dist` from package build scripts (prune only orphaned outputs when source files are deleted or renamed, and keep `just js clean` for full wipes), move `test-dts/tsconfig.json` checks from `tsc` to `bun check --no-script` (verifying identical `.d.ts` strictness), and adopt `tsgo` (`@typescript/native-preview`) for `.d.ts`/`.js` emit where `bun check` cannot emit declarations yet (falling back to `tsc` only if a package hits a verified `tsgo` emit gap). Eliminate duplicate typecheck passes where `bun check` / `tsgo -b` already checks the same files.
2. **Host-aware local parallelism**: Replace unconditional `--sequential` in `sh/js/workspace.py` with bounded parallelism that respects `quest gate` / host load headroom (so single-agent local checks run concurrently without oversubscribing shared multi-agent hosts as `#6256` guarded against), and overlap `build` with read-only checks where safe alongside `js`/`dead_code` ordering.
3. **Content-hashed TypeDoc cache**: Cache `js/common/api.ts` results locally (under `.tmp/` or `node_modules/.cache/`) keyed by the SHA-256 of the package's emitted `dist/**/*.d.ts`, its `package.json` exports, the resolved workspace/installed dependency declaration inputs and dependency `package.json` export maps (the ordered specifier-to-file mappings that `js/common/api.ts` reads when choosing export names), `js/common/api.ts` itself, and the TypeDoc version, and always compare the cached/generated report against the committed API report file. When multiple packages do invalidate, run TypeDoc in one shared Bun process instead of spawning N cold processes.
4. **Fast install check preserving `libav` invalidation**: Replace the `uv run --no-project python sh/js/install.py frozen` startup tax with a fast Bun-native check that preserves the full build-input fingerprint (including `bun.lock`, `flake.nix`, `flake.lock`, `js/libav/**` such as `js/libav/package.nix`, and workspace `package.json` files) plus the `js/libav` WASM output-existence check, falling back to `bun install --frozen-lockfile` whenever any input or output stamp changes.

Acceptance:

- Measure before and after wall and CPU time for warm `just js check` and `just js test` on (a) a 1-line internal edit in `js/net/src/track.ts` (no `.d.ts` change), (b) a `.d.ts`-changing edit, and (c) a cold checkout.
- Verify `just js check`, `just js test`, `just biome`, and `fallow` pass with identical outputs and stale deleted files do not linger in `dist/`.

Public API: none. Wire: none.

## Related

- [Adopt quest.toml content-addressed task graph for non-Rust checks](/quest/0.22.0/quest-task-cache.md) - generalizes cached JS/TS checks across Kixel repos via `kixel-ai/quest`
