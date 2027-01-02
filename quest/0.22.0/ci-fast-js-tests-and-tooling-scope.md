# [M] Fix JS test load-average throttling, prune slow duplicate tests, and narrow tooling test fallbacks

## Goal

Eliminate the remaining >60s wall-time bottlenecks in `just ci` / `main` queue after heavy strict checks move async:
1. Cut `test js_test` wall time from **122–176s to <=35s** by fixing `sh/js/workspace.py`'s `test_capacity()` load-average collapse and trimming the slowest `js/net` / `js/watch` test outliers.
2. Cut the worst Rust unit-test outliers in `test rs` (starting with the duplicate 13s `finished_producers_are_bounded_by_catalog_history` tests in `libmoq` and `moq-ffi` and top >5s tests in `moq-net`, `moq-cli`, and `moq-tokio`).
3. Cut `check tooling` wall time from **85–116s (556–982s CPU) to <=25s** by speeding up the 3 dominant tooling test files (`sh/rs/select.test.py`, `sh/dispatch-query.test.py`, `sh/api-diff/run.test.py`) and narrowing `sh/gh/tooling-tests.py`'s all-68-files fallback on non-script changes.

Non-goals: pruning `rs/moq-mux` and `test/ts/` (tracked in [prune-tests-moq-mux-ts.md](/quest/0.23.x/prune-tests-moq-mux-ts.md)); full FFI/wrapper pruning (tracked in [prune-ffi-binding-tests.md](/quest/0.24/prune-ffi-binding-tests.md)); changing public APIs or wire formats; weakening assertions or adding retries.

## Plan

Decided 2027-01-02 (maintainer, `/quest-plan` for `kixel-ai/quest#3220` 10-minute merge ceiling): ✅ fix the root wall-clock and CPU bottlenecks in `js_test`, `test rs`, and `check tooling` directly so `main` merges stay comfortably <=10 min and local `just ci` stops starving agent hosts.

### Measured baseline (2027-01-02 Queue logs)

- **`test js_test` (148s wall in job `164928126470`, 156–176s in sibling runs)**:
  - `sh/js/workspace.py:194-213` scales `test_capacity()` down via `1.0 - max(0, os.getloadavg()[0] - 1) / cpus`. On the 64-core queue runner (running `test rs` + `check rattle` concurrently) and on busy agent hosts, 1-min load >= CPUs forces `test_capacity()` to **1**, executing `@moq/net` (161 test files, **66.93s** as `test[1/1]`) and `@moq/watch` (81 test files, **44.39s** as `test[1/1]`) completely single-threaded. Every other JS package is <8s.
  - `js/net/src/` alone holds ~2 MB of test files (`resume.test.ts` 459 KB, `track.test.ts` 434 KB, `lite/publisher.test.ts` 339 KB, `lite/subscriber.test.ts` 269 KB, `origin.test.ts` 219 KB).
- **`test rs` (job `164947147166`, 16,062 tests / 1,674s test-CPU)**:
  - #1 & #2 slowest individual Rust tests are identical copies: `libmoq` `publish::retention::finished_producers_are_bounded_by_catalog_history` (**12.97s**) and `moq-ffi` `test::retention::finished_producers_are_bounded_by_catalog_history` (**12.84s**).
  - Top >6s tail tests: `moq-net` `lite07_route_skip_accumulation_unplaced_probe` (12.34s), `lost_proof::a_single_route_relay_recovers_from_lost_proof` (10.18s), `live_join::a_sparse_mesh_live_join_survives_repeated_probes_past_5126_groups` (9.72s), `route_audit::contest::...` (9.24s), `moq-cli` `integration::adapt::*` (8.96s / 7.11s / 7.02s), `cache_oracle::a_racing_cache_stays_lawful` (8.48s), `moq-relay` `quic_sim::a_group_carries_a_bulk_transfer_losslessly` (7.54s), `moq-tokio` `connection::handover::{handoff,dials,redial}` (6.04s / 5.80s / 5.71s).
- **`check tooling` (85–116s wall, 556–982s CPU in jobs `165021558457`, `164979154544`, `164928126470`)**:
  - `sh/gh/tooling-tests.py:92-104` falls back to running all 68 test files whenever any non-script path in `tooling`'s scope changes (e.g., `Cargo.toml`, `Cargo.lock`, `bun.lock`, `quest.toml`, workflows).
  - Three test files dominate wall time: `sh/rs/select.test.py` (**15.6s**), `sh/dispatch-query.test.py` (**25s+**), and `sh/api-diff/run.test.py` (**~30s**, documented in `tooling-tests.py:36`).

### Implementation steps

1. **Fix `sh/js/workspace.py` `test_capacity()` concurrency collapse**:
   - Stop collapsing `test_capacity()` to `1` on `os.getloadavg()[0]` spikes during dedicated CI / queue runs (`GITHUB_ACTIONS == "true"` or `CHECK_DEDICATED_HOST == "1"`) and give local runs a sensible floor derived from `QUEST_WORKERS` (matching `sh/workers.sh` and `quest gate` admission, which already controls host-level concurrency).
   - Keep the existing file-lock admission pool and update `sh/js/workspace.test.py` with tests covering high-load dedicated-CI and local worker budgets.
2. **Profile and trim top JS & Rust test outliers**:
   - Profile per-file and per-test timings in `js/net` and `js/watch`; fix unnecessary fake-clock churn, oversized test loops, or redundant duplicate cases (without deleting distinct behavioral coverage).
   - Fix `rs/libmoq/src/publish/retention.rs:73` and `rs/moq-ffi/src/test/retention.rs:57` (13s each: eliminate duplicate/excessive iteration churn in debug mode, and keep only the boundary assertion needed in each crate), and optimize the top >5s tests in `moq-net`, `moq-cli`, and `moq-tokio` (e.g., reducing unoptimized group counts / redundant fixture setups while preserving the exact invariant tested).
3. **Speed up and narrow `check tooling`**:
   - Profile `sh/rs/select.test.py`, `sh/dispatch-query.test.py`, and `sh/api-diff/run.test.py`; eliminate repeated cold git/cargo/bash fixture setup per test method (e.g., share read-only fixtures per class with `setUpClass` where hermetic, or shard heavy unittest classes across `xtask jobs test` workers).
   - Narrow `sh/gh/tooling-tests.py`'s fallback for non-script files (using `quest.toml`'s task path ownership or explicit non-script matchers so e.g. a `Cargo.lock` or workflow edit doesn't force `sh/api-diff/run.test.py` and every unrelated bench/infra test to run), backed by unit tests in `sh/gh/tooling-tests.test.py`.
4. **Verify**:
   - Measure and report paired before/after wall & CPU times for `test js_test` (under concurrent load), `check tooling`, and the fixed Rust tests (`libmoq`, `moq-ffi`, `moq-net`, `moq-cli`, `moq-tokio`), plus `just gh test` and `just ci`.

Public API: none. Wire: none.

## Related

- [Cap main merges at 10 minutes by moving heavy strict checks async](/quest/0.22.0/ci-10m-main-queue-tiering.md) - sibling `main`-merge latency quest
- [Prune and consolidate rs/moq-mux and test/ts suites](/quest/0.23.x/prune-tests-moq-mux-ts.md) - separate `moq-mux` and `test/ts` pruning
- [Prune redundant moq-ffi and binding tests to focus on FFI boundary contracts](/quest/0.24/prune-ffi-binding-tests.md) - separate full FFI/wrapper pruning
- [kixel-ai/quest#3220](https://github.com/kixel-ai/quest/pull/3220) - 10-minute merge ceiling and worth-it compute vision update
