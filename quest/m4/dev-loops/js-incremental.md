# [M] Incremental JS/TS builds, parallel local checks, and cached TypeDoc API checks

## Goal

Cut local `just js check` and `just js test` turnaround by 5x to 15x (from ~30 to 60 s down to ~3 to 5 s on a warm `@moq/net` edit) by preserving incremental TypeScript build info, running local workspace checks in parallel, hash-caching TypeDoc API checks by `.d.ts` output, and replacing the `uv + python` install check with a fast Bun stat path.

Non-goals: changing JS/TS runtime behavior, published bundle outputs, or `js/*/dist/` package structure; building a cross-repo JS runner here (generic parts later move into `kixel-ai/swole` via [adopt-swole-runner](/quest/m4/dev-loops/adopt-swole-runner.md)).

## Plan

Baseline (2026-11-28 audit of `sh/js/workspace.py`, `sh/js/install.py`, `js/common/api.ts`, and `js/*/package.json`):

- `sh/js/workspace.py:174` forces `--sequential` for local runs across up to 37 workspaces and serializes `build` after `readonly` (only `GITHUB_ACTIONS=true` runs `--parallel` and overlaps `build`).
- Every package's `build` script runs `rm -rf dist && tsc -b tsconfig.build.json ...`, wiping `.tsbuildinfo` on every single run (~20 s wasted rebuilding unchanged packages).
- Each published package is typechecked three times: `bun check --no-script`, `tsc -b` + `test-dts/tsconfig.json`, and `js/common/api.ts` (which copies `dist/` to `/tmp`, symlinks `node_modules`, and spawns a cold Bun + TypeDoc JS TypeScript 6 process per package even when zero `.d.ts` files changed).
- Every `js`, `biome`, and `markdown` invocation runs `uv run --no-project python sh/js/install.py frozen`, shelling through `uv` + Python + `git ls-files` + SHA-256 hashing `bun.lock`, `flake.nix`, `flake.lock`, `js/libav/**`, and all 37 `package.json` files.

Approach:

1. **Incremental TS builds**: Enable `composite: true` / persistent `.tsbuildinfo` across `js/*/tsconfig.build.json`, remove `rm -rf dist` from package build scripts (prune only orphaned outputs when source files are deleted or renamed, and keep `just js clean` for full wipes), and eliminate duplicate typecheck passes where `tsgo` / `tsc -b` already checks the same files.
2. **Parallel local execution**: Remove the local `--sequential` restriction in `sh/js/workspace.py` and overlap `build` with read-only checks locally (matching CI while respecting `quest gate` admission and keeping `js`/`dead_code` ordering safe).
3. **`.d.ts`-hashed TypeDoc cache**: Cache `js/common/api.ts` results locally (under `.tmp/` or `node_modules/.cache/`) keyed by the SHA-256 of the package's emitted `dist/**/*.d.ts` + `package.json` exports + TypeDoc version, so edits that don't alter public `.d.ts` skip TypeDoc in <10 ms; when multiple packages do change, run TypeDoc in one shared Bun process instead of spawning N cold processes.
4. **Fast install check**: Replace the `uv run --no-project python sh/js/install.py frozen` hot check with a ~10 ms Bun/stat stamp check (falling back to full `bun install --frozen-lockfile` only when lockfile or manifest mtimes/hashes change).

Acceptance:

- Measure before and after wall and CPU time for warm `just js check` and `just js test` on (a) a 1-line internal edit in `js/net/src/track.ts` (no `.d.ts` change), (b) a `.d.ts`-changing edit, and (c) a cold checkout.
- Verify `just js check`, `just js test`, `just biome`, and `fallow` pass with identical outputs and stale deleted files do not linger in `dist/`.

Public API: none. Wire: none.

## Related

- [Adopt swole's fast linker, test runner, and polyglot diff-scoped checks](/quest/m4/dev-loops/adopt-swole-runner.md) - generalizes cached JS/TS checks across Kixel repos via `kixel-ai/swole`
