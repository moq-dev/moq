# [M] Reclaim per-worktree build bloat across target dirs, FFI copies, and clean

## Goal

Cut per-worktree disk usage (currently up to 37 GiB per worktree and 247.8 GiB across 23 worktrees on `/scratch`) by cleaning ephemeral secondary Cargo target directories, eliminating redundant copies of 535 MiB `libmoq_ffi.a` and 133 MiB `libmoq_ffi.so` across FFI checks, and fixing `sh/clean.sh` to cover all generated build trees and active worktree locations.

Non-goals: changing release packaging layouts, adding a persistent host-wide `xtask` cache (keeping per-worktree `target/xtask`, which is only 1.1% / 2.6 GiB total and disappears with `cargo clean` and worktree removal), altering `mbx` global store policies outside this repo, or deleting source or untracked work.

## Plan

Measured across 23 worktrees under `/scratch/t3/worktrees/moq/*` (2026-12-28 resource audit, 247.8 GiB subtotal):

- Secondary `CARGO_TARGET_DIR` trees consume **88.4 GiB** across worktrees (up to ~15 GiB in one worktree): `target/send-depth` (26.7 GiB across 8 worktrees, 7 lanes = 3.1-3.6 GiB/wt), `target/cross*` (19.5 GiB across 9 worktrees, 2.4-2.7 GiB/wt), `target/check-{doc,lint-targets}` (19.2 GiB across 10 worktrees, 2.2-2.3 GiB/wt), `target/api-diff-lanes` (14.2 GiB across 3 worktrees, 18 lanes = 6.2-6.4 GiB/wt), `target/other` (6.7 GiB), `target/xtask` (2.6 GiB across 14 worktrees, 182-346 MiB/wt), `target/ffi-testing` (2.0 GiB).
- FFI check outputs consume up to **5.5 GiB in one worktree** (`t3-abf93ae6`): **6 copies of 535 MiB `libmoq_ffi.a`** (3.2 GiB in `c/moq/build/{package,prefix}`, `cpp/moq/build/{package,prefix}`, `dist/{go-libs,go-ffi-pkg}`), **8 statically linked 209-256 MiB probe/interop binaries** (1.8 GiB), and **4 copies of 133 MiB `libmoq_ffi.so`** (531 MiB).
- `.tmp` accumulates up to **6.1 GiB** per worktree (8.2 GiB total, mostly `.tmp/harness` and scratch worktrees).
- `sh/clean.sh:26-63` does not remove `c/moq/build`, `cpp/moq/build`, or `.tmp`, and `sh/clean.sh all` only walks `.claude/worktrees/*/` (missing `/scratch/t3/worktrees/moq/*` and other `git worktree list` entries).

### Settled design

1. **Clean ephemeral secondary Cargo target dirs**:
   - In `sh/api-diff/isolated.py` and `sh/rs/send-depth.sh`, remove temporary lane build trees on completion when `GITHUB_ACTIONS != true` (or reuse one target dir locally, since `mbx` already caches individual crate compilations). Lane-count capping itself lives in [local-concurrency-budgets.md](/quest/0.22.0/local-concurrency-budgets.md) to avoid conflicting edits to those two scripts.
   - In `sh/dispatch.d/rust.sh`, when `CHECK_PARALLEL_RUST` is unset locally, reuse the default `CARGO_TARGET_DIR` (or clean `target/check-doc` / `target/check-lint-targets` intermediates) instead of leaving 2.3 GiB of duplicate check targets in every worktree.
2. **Eliminate redundant FFI binary copies and clean local probe outputs**:
   - `_moq_stage` in `cpp/moq/cmake/moq-ffi.cmake` already hardlinks when possible; the real 535 MiB copies in C and C++ checks come from `cmake --install` into `c/moq/build/prefix` and `cpp/moq/build/prefix` (`sh/c/check.sh` and `sh/cpp/check.sh`), plus `cp` calls in `sh/go/stage.sh` and `sh/kt/generate.sh`. Use `cp --reflink=auto` or hardlinks where supported on the same filesystem for Go/Kotlin staging, and avoid duplicating `libmoq_ffi.a` in `c/moq/build/prefix` and `cpp/moq/build/prefix` during local checks (or remove the install prefix and linked probe binaries on clean exit).
   - In `sh/c/check.sh`, `sh/cpp/check.sh`, and `sh/go/check.sh`, stage disposable probe/test binaries into a temp directory cleaned on successful exit (or remove linked probe binaries after they pass) so local checks do not leave 3-5 GiB of dead probes behind while preserving failing logs/artifacts for debugging.
3. **Fix `sh/clean.sh` completeness and worktree discovery**:
   - Delete `c/moq/build`, `cpp/moq/build`, and disposable `.tmp` subtrees (preserving active lockfiles if any, or deleting `.tmp` cleanly in `here`; `cargo clean` already removes `target/` and all its subdirectories).
   - Update `sh/clean.sh all` to enumerate worktrees via `git worktree list --porcelain` (skipping the current checkout already cleaned and documenting the idle-host caveat) instead of hardcoding `.claude/worktrees/*/`.

### Verification

- Measure per-worktree disk usage before and after running `just c check`, `just cpp check`, `just go check`, `just rs send-depth`, and `just clean`, confirming multi-GiB reduction and zero stale `c/moq/build` or `cpp/moq/build` left after `just clean`.
- Add or update tooling tests covering `sh/clean.sh`.
- Run `just ci`.

Public API: none. Wire: none.

## Related

- [Bound local per-worktree parallelism and unify quest gate admission](/quest/0.22.0/local-concurrency-budgets.md) - bounds local lane counts for `send-depth` and `api-diff`
- [Cut target/debug/deps test binary bloat and stale executable accumulation](/quest/0.22.0/rust-test-binary-bloat.md) - addresses the remaining 132 GiB inside `target/debug`
