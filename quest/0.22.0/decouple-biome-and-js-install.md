# [S] Decouple biome and tooling checks from bun install and enable Bun cache hardlinking

## Goal

Eliminate the 976 MiB per-worktree `node_modules` copy and `js/libav` build triggered on non-JS worktrees by `just biome` and `just gh test`, and configure Bun's install cache so worktrees on `/scratch` hardlink `node_modules` instead of physically copying every file across filesystems.

Non-goals: removing `no-double-cast.ts` or `no-polling-interval.ts` enforcement, changing published JS package contents, or weakening Biome's checks.

## Plan

Measured on this host (2026-12-28 resource audit):

- `$HOME/.bun/install/cache` lives on `/` (`/dev/nvme0n1p2`), while worktrees under `/scratch/t3/worktrees/moq/*` and `$HOME/.cache` live on `/dev/md0`. Cross-filesystem hardlinks fail (`EXDEV`), confirmed by `stat -c '%h'` = `1` across `node_modules` in multiple worktrees. Each worktree physically copies **976 MiB** (`10.7 GiB` across 11 worktrees: `@cloudflare` 153 MiB, `@biomejs` 148 MiB, `@fallow-cli` 119 MiB, `@rolldown` 46 MiB, `@img` 37 MiB, `hls.js` 32 MiB, `fallow-type-aware` 30 MiB, `typedoc` 27 MiB, `webpack` 23 MiB, `miniflare` 21 MiB).
- `justfile:136` (`just biome`) unconditionally runs `sh/js/install.py frozen`, which runs `bun install --frozen-lockfile` + `package.json:31` `"postinstall": "bun run --cwd js/libav build"` (which calls `nix eval .#moq-libav.drvPath` and stages `js/libav/dist`), even when only JSON/YAML/TOML/Rust files changed.
- `js/common/lint-ratchet.ts:4-5` imports `@babel/parser` and `@babel/types` from `node_modules` solely for `no-double-cast.ts` and `no-polling-interval.ts`.
- `rs/xtask/src/jobs.rs:84` unconditionally runs `sh/js/install.py frozen` before `just gh test`, even when the selected tooling tests are pure Python/shell tests that need no `node_modules`.

### Settled design

1. **Same-filesystem Bun cache hardlinking**: in `sh/js/install.py` (and/or `flake.nix` `mkDevShell` env when `BUN_INSTALL_CACHE_DIR` is unset), default `BUN_INSTALL_CACHE_DIR` to `${XDG_CACHE_HOME:-$HOME/.cache}/bun/install/cache` (respecting an explicit `BUN_INSTALL_CACHE_DIR` override). On hosts where `$HOME/.cache` shares the scratch filesystem (`/dev/md0`), Bun hardlinks instead of byte-copying 976 MiB per worktree.
2. **Decouple `just biome` from full workspace `bun install` and `js/libav`**:
   - Provide `biome` directly in `flake.nix` (`lintDeps`, pinned to match `package.json`'s `@biomejs/biome` version, keeping `bun biome` fallback on host toolchains/Windows) so `sh/js/biome.sh` does not require `node_modules`. Add `flake.lock` (and `flake.nix` if the pin lives there) to the `biome` module's scope and `full=` in `sh/dispatch.d/js.sh:16-18` (and `[tests.biome]` inputs in `quest.toml`) so a Nix Biome bump always triggers a full scan.
   - Keep `"postinstall": "bun run --cwd js/libav build"` in root `package.json` so plain `bun install` callers (`bench/browser/run.sh:177`, `js/libav/README.md:20`, and contributors) continue to get `js/libav/dist` automatically. Add a `--no-scripts` mode to `sh/js/install.py` (passing `bun install --ignore-scripts`, as `sh/api-diff/run.sh:592` already does, with its own stamp so a subsequent full JS install still builds `js/libav/dist`) for lint-only paths that only need `node_modules` without `js/libav`.
   - Skip `sh/js/install.py` (and `no-double-cast.ts` / `no-polling-interval.ts`) when `just biome --files=...` touches no `.js`/`.ts`/`.jsx`/`.tsx`/`.mts`/`.cts`/`.mjs`/`.cjs`/`.vue` or `js/common/*.allow` files, or replace `@babel/parser` in `lint-ratchet.ts` if a zero-`node_modules` parser (such as Bun's built-in parser or Biome GritQL rules) preserves identical line-accurate diagnostics (proven against `js/common/lint-ratchet` tests).
3. **Avoid unconditional `bun install` in `just gh test`**: in `rs/xtask/src/jobs.rs:84`, run `sh/js/install.py frozen` only when at least one selected tooling test actually needs workspace `node_modules` (rather than pure Python/shell tests).

### Verification

- Verify `stat -c '%h'` > 1 (hardlinked) across two worktrees on `/scratch` after running `sh/js/install.py frozen` with default `BUN_INSTALL_CACHE_DIR`.
- Verify `just biome --files=...` on a JSON/YAML/Markdown-only diff succeeds in a fresh worktree without creating `node_modules` or `js/libav/dist`.
- Verify `no-double-cast.ts`, `no-polling-interval.ts`, `sh/js/install.test.py`, and `just gh test` stay green.
- Run `just ci`.

Public API: none. Wire: none.

## Related

- [Reclaim per-worktree build bloat across target dirs, FFI copies, and clean](/quest/0.22.0/worktree-disk-and-clean.md) - covers Rust and FFI per-worktree disk bloat
- [Trim narrow Nix dev shells and redundant merge-queue work](/quest/0.22.0/narrow-shells-and-queue-fast-path.md) - keeps lightweight linters available in narrow `.#rs` and `.#js` shells
