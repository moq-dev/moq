# [M] Remove check-lane lock contention and narrow quest.toml cache keys

## Goal

Eliminate avoidable serialization across parallel check lanes and `quest test` units, stop redundant `cargo metadata` invocations and per-unit JS static check repeats, and narrow over-broad `quest.toml` and `sh/dispatch.sh` cache invalidations so unchanged work skips cleanly across edits and worktrees.

Non-goals: weakening check soundness (every input a task reads must stay in its cache key, verified by `sh/quest-tasks.test.py` and `sh/rs/select.test.py`).

## Plan

Identified in the 2026-12-28 resource and concurrency audit:

- **FFI lanes stall on `rs`'s `target/.cargo-lock`**: `sh/dispatch.d/ffi.sh:15-31` puts `c`, `cpp`, `kt`, and `go` in separate lanes from `lane=rust`, yet all four run `cargo build-ffi` in the default root `target/` directory locked by `test_rs` (which uses different features and `RUSTC_WORKSPACE_WRAPPER=clippy-driver`), occupying `CHECK_JOBS` slots waiting on Cargo's lock. Additionally, `sh/c/check.sh:74` and `sh/cpp/check.sh:74` run `cargo build-ffi` and then `cmake --build` runs `cargo build-ffi` again.
- **`quest test` `js-check` serializes behind `.tmp/js-dist.lock` and repeats static checks**: `quest.toml:49-111` fans out one `sh/js/workspace.py check --units ...` process per JS package, but each process runs repo-wide static checks (`stats-docs.py`, `protocol-registry.py`, `grep import.meta.env`, `playwright.py`, `js/common/deps.ts`) redundantly and then blocks on checkout-wide `.tmp/js-dist.lock` (`sh/js/workspace.py:242-259,390`) for the entire build + API report + `check_dist` phase.
- **Over-broad cache keys**:
  - `quest.toml:227-238` gives `[tests.go]`, `[tests.c]`, and `[tests.cpp]` `inputs = ["rs/", ...]` (the entire `rs/` tree), so editing `rs/moq-relay` or `rs/moq-hls` busts C, C++, and Go task caches even though `moq-ffi` does not depend on them.
  - `quest.toml:49-165` gives `[tests.js-check]` and `[tests.js-test]` shared `inputs` including `drafts/`, `skills/`, `test/soak/`, `test/video-quality/`, etc., busting every JS package's cache on unrelated edits.
  - `py`, `kt`, `rattle`, and `dead_code` have no `quest.toml` task entries, so identical passes are never shared via Quest's task cache across worktrees.
  - `sh/dispatch.sh:370-387` hashes the entire working tree in `memo_key` (so editing `quest/*.md` or `README.md` invalidates local `rs*` memos).
- **Repeated `cargo metadata` overhead**: `sh/rs/select.sh:60,267,286,306,463` invokes `cargo metadata --format-version 1 --no-deps` up to 4-5 times per invocation (and `select.sh` runs up to 5 times per `just ci`).

### Settled design

1. **Decouple `cargo build-ffi` from `rs`'s `target/.cargo-lock`**:
   - Give the shared FFI build its own `CARGO_TARGET_DIR` (for example `target/ffi`, used consistently across `c`, `cpp`, `kt`, `go`) without switching `sh/c/check.sh` or `sh/cpp/check.sh` to `--ffi-dir` (which would bypass the CMake source-build path and `sh/c/check.sh:80,87` superbuild/cross-compile-refusal/target-dir probes; sharing `target/ffi` makes CMake's `cargo build-ffi` a fast freshness check while keeping full source-build coverage).
   - Coordinate the shared `cargo build-ffi` across `c`/`cpp`/`kt`/`go` so binding lanes do not burn `CHECK_JOBS` slots waiting on Cargo locks.
2. **Fix `js-check` serialization and redundant per-unit static checks**:
   - Split repo-wide JS static checks (`stats-docs.py`, `protocol-registry.py`, `import.meta.env`, `playwright.py`, `deps.ts`, `check_harnesses`) into a single lightweight `quest.toml` task (`js-static`) for local `quest test` runs; keep running them in the non-`--units` `workspace.py check` path (`just js check-changed`, which the merge queue runs with `cached()` false) so only per-unit `--units` invocations skip them.
   - Narrow `.tmp/js-dist.lock` in `sh/js/workspace.py` (for example read/write locking `LOCK_SH` for readers and per-package locks for independent builds, or batching missed units cleanly) so independent JS packages build concurrently without serializing behind one coarse lock.
3. **Narrow `quest.toml` and `memo_key` invalidations and expand task-cache coverage**:
   - Scope `[tests.go]`, `[tests.c]`, and `[tests.cpp]` `inputs` in `quest.toml` to `moq-ffi`'s actual workspace crate closure (enforced by `sh/quest-tasks.test.py` against `cargo metadata`, so a new `moq-ffi` dependency never silently drifts out of `inputs`).
   - Split doc-only/non-package paths (`drafts/`, `skills/`, and non-JS `test/` harnesses) into a dedicated `js_doc` dispatch scope (or update `test_each_task_reads_what_selects_its_module` in `sh/quest-tasks.test.py` to check per-module/union soundness cleanly) before trimming them out of `[tests.js-check]`/`[tests.js-test]` shared `inputs` (keeping them on `[tests.js-doc]` and any specific test package that reads them, verified by `sh/quest-tasks.test.py` and `sh/js/workspace.test.py`).
   - Add `quest.toml` tasks for `py`, `kt`, `rattle`, and `dead_code` (matching `sh/dispatch.d/*` scopes and `sh/quest-tasks.test.py`).
   - Exclude purely non-code paths that no Rust phase reads (starting with `quest/`) from both the working-tree `snapshot()` and the `$changed` file list hashed inside `sh/dispatch.sh`'s `memo_key` (`sh/dispatch.sh:487`), verified against `sh/rs/reads.sh`.
4. **Cache `cargo metadata` once in `sh/rs/select.sh`**: capture `cargo metadata --locked --format-version 1 --no-deps` once per `select.sh` invocation and reuse it in `select_packages`, `required_features`, `lint_target_args`, `has_lib`, and `cross`.

### Verification

- Run `python3 sh/quest-tasks.test.py`, `python3 sh/js/workspace.test.py`, `python3 sh/rs/select.test.py`, and `python3 sh/dispatch-query.test.py`.
- Confirm with `quest test --explain-key` that editing `rs/moq-relay` does not change `c`/`cpp`/`go` task keys, editing `quest/*.md` does not bust local `rs` memos, and `js-check` no longer runs `stats-docs.py`/`deps.ts` once per package.
- Run `just ci`.

Public API: none. Wire: none.

## Related

- [Bound local per-worktree parallelism and unify quest gate admission](/quest/0.22.0/local-concurrency-budgets.md) - coordinates lane counts and local worker budgets
- [Reclaim per-worktree build bloat across target dirs, FFI copies, and clean](/quest/0.22.0/worktree-disk-and-clean.md) - avoids copying 535 MiB FFI archives across bindings
