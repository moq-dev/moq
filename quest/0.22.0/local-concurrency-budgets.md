# [M] Bound local per-worktree parallelism and unify quest gate admission

## Goal

Prevent concurrent agent worktrees on many-core hosts (such as 128-core Linux boxes) from oversubscribing CPU and RAM during `just check` and `just ci`, by bounding local per-worktree lane and inner-tool parallelism and routing every CPU-heavy local check through `sh/local.sh` (`quest gate`) while keeping single-tenant dedicated-runner parallelism unchanged under `GITHUB_ACTIONS=true`.

Non-goals: weakening CI coverage, changing `quest gate` itself (`kixel-ai/quest`), or reducing concurrency on dedicated single-tenant CI runners.

## Plan

Measured on a 128-core / 502 GiB Linux host (2026-12-28 resource audit): local checks currently assume one checkout owns the entire machine:

- `sh/dispatch.sh:95-98` defaults `CHECK_JOBS=6` and `CHECK_PARALLEL_RUST=1` whenever `nproc >= 64` (written for the single-tenant 64-core merge queue runner in `.github/workflows/queue-build.yml`), so every agent worktree launches up to 6 heavy lanes at once.
- `sh/rs/nextest.sh:24-28` caps `TOKIO_WORKER_THREADS=2` locally but leaves `NEXTEST_TEST_THREADS` unset (defaulting to `num-cpus` = 128 test processes per worktree, vs `24` in `queue-build.yml:62`), while `mbx` sets `scheduler.tests = false`.
- `sh/rs/send-depth.sh:91-97` computes `lanes=$((cpus / 4))` (capped at 7) and `jobs=$((cpus / lanes))` (`7 x -j 18 = 126` concurrent `rustc` jobs).
- `sh/api-diff/isolated.py:30-59` sets `limit = cpus // 4` (up to 32 lanes; 18 observed live) with `-j(cpus // count)`, and `sh/api-diff/run.sh:349-361` spawns up to `nproc` (128) concurrent `cargo semver-checks` processes.
- `sh/rs/cross-lint.sh:105-116` runs two concurrent `cargo clippy` processes (`target/cross` and `target/cross-ios`) without a `-j` cap.
- `sh/js/workspace.py:338` uses `BoundedSemaphore(os.cpu_count())` (128 concurrent `bun`/`tsc`/`vite` builds per worktree), unlike its own load-aware `test_capacity()` (`sh/js/workspace.py:180-194`).
- `rs/xtask/src/jobs.rs:42` leaves `limit = usize::MAX` for `Pool::Check` (24 jobs from `sh/gh/check.txt`) and `Pool::Lint` (~16 jobs in `just rs lint`).
- `sh/cpp/check.sh:121` runs unbounded `cmake --build --parallel` inside two parallel subshells (`test-17` and `test-23`).
- `sh/c/check.sh`, `doc/lib/snippets/check.py` (`rs_snippets`), `just js dead-code` (`fallow`), and `rs/xtask/src/jobs.rs` (`just gh check`, `just gh test`, `just rs lint`) bypass `sh/local.sh` (`quest gate`) completely, while `sh/dispatch.sh` lets each lane admit independently (up to 6 simultaneous gates per checkout).

### Settled design

1. **Gate dedicated-host lane fan-out on CI**: in `sh/dispatch.sh`, default `CHECK_JOBS=6` and `CHECK_PARALLEL_RUST=1` only when `GITHUB_ACTIONS=true` (or an explicit `CHECK_DEDICATED_HOST=1`). Locally default to `CHECK_JOBS=${CHECK_JOBS:-2}` and `CHECK_PARALLEL_RUST=${CHECK_PARALLEL_RUST:-}` so multi-agent parallelism comes from sibling worktrees instead of 6 concurrent Cargo lanes per worktree.
2. **Single local worker budget**: define a shared helper or environment default (honoring `QUEST_WORKERS` if set, and explicit caller overrides like `NEXTEST_TEST_THREADS`, `CARGO_BUILD_JOBS`, `API_DIFF_LANES`, `CHECK_TOOLING_JOBS`) that caps local inner parallelism per worktree (for example `min(nproc, 8)` or `min(nproc, 16)` when `GITHUB_ACTIONS != true`, keeping full `nproc` in CI) and apply it consistently to:
   - `sh/rs/nextest.sh` (`NEXTEST_TEST_THREADS`)
   - `sh/rs/send-depth.sh` (cap `lanes` to 1-2 locally and bound `jobs` by the local budget)
   - `sh/api-diff/isolated.py` (cap `API_DIFF_LANES` and `-j` locally) and `sh/api-diff/run.sh` (cap parallel `cargo semver-checks`)
   - `sh/rs/cross-lint.sh` (pass `-j` bounded by the local budget across host + iOS clippy)
   - `sh/js/workspace.py` (replace `os.cpu_count()` on `slots` with a local cap / load-aware budget like `test_capacity()`)
   - `rs/xtask/src/jobs.rs` (cap `Pool::Check` and `Pool::Lint` to the same worker budget instead of `usize::MAX`)
   - `sh/cpp/check.sh` (pass explicit `--parallel <N>` to `cmake --build`)
3. **Close `sh/local.sh` admission gaps**: route `sh/c/check.sh`, `rs_snippets` (`sh/dispatch.d/rust.sh`), `js dead-code` (`js/justfile`), and `xtask` `Pool::Check`/`Pool::Test`/`Pool::Lint` through `sh/local.sh` so `LOCAL_SUPERVISED=1` prevents nested double-gating while no CPU-heavy local step bypasses `quest gate`.

### Verification

- Update or add unit/tooling tests (`sh/dispatch-query.test.py`, `sh/js/workspace.test.py`, `sh/rs/select.test.py`, and `sh/gh/tooling-tests.py` coverage) verifying CI vs local defaults and caller override precedence.
- Measure solo vs 2-worktree concurrent plain `just check` runs (or first let `bench/local.py` make `--workers` optional so it can leave `NEXTEST_TEST_THREADS` unset, as it already does for `CHECK_JOBS`) before and after to confirm the new default cap lowers peak load with zero OOM/timeout regressions.
- Run `just ci`.

Public API: none. Wire: none.

## Related

- [Reclaim per-worktree build bloat across target dirs, FFI copies, and clean](/quest/0.22.0/worktree-disk-and-clean.md) - caps local secondary target directories left behind by `send-depth` and `api-diff-lanes`
- [Remove check-lane lock contention and narrow quest.toml cache keys](/quest/0.22.0/dispatch-locks-and-task-cache.md) - removes lock contention across parallel lanes and `quest test` units
