# [S] Optimize the top slow Rust tests without weakening PR-gate coverage

## Goal

Cut the ~200+ test-slot seconds and 16.25s single-test wall bottleneck spent in the slowest non-pruned Rust tests (`moq-cli::integration rtsp::every_rtsp_session_is_a_fresh_broadcast`, `kixel-net` `multicast_search`, `moq-net` `publisher_accounting`, and `moq-net` `mesh_sweep`) by 5-10x while preserving full PR-gate search depth and behavioral assertions.

Non-goals: weakening exhaustive search bounds or moving PR-gate invariants to Nightly; pruning `rs/moq-net` test volume or shrinking `a_sparse_live_track_keeps_a_bounded_record` (already owned by [prune-tests/moq-net](/quest/0.22.0/prune-tests/moq-net.md)).

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` 10x dev CPU):

- ✅ Keep full PR-gate search depth and compile hot search code optimized (`[profile.dev.package.kla] opt-level = 3` and optimized pure-compute search loops + injectable RTSP test backoff) so exhaustive checks run 5-10x faster in debug without dropping coverage (rejected: shrinking PR-gate search depth to Nightly; leaving search tests solely to `swole test` caching).

Baseline (2026-12-10 audit of all 15,835 tests in run `48681438527`, 905.4 test-slot seconds total; 90 tests = 0.6% consume 38.9% / 351.6s):

- `moq-cli::integration rtsp::every_rtsp_session_is_a_fresh_broadcast` (`rs/moq-cli/tests/integration/rtsp.rs:131`): **16.25s** on every `moq-cli` run (single-test critical path even on a 2-crate `moq-transcode` PR!) because the child `moq` process waits out real RTSP reconnect backoff timers.
- `kixel-net route::tests::multicast_search::every_order_on_a_triangle_keeps_the_multicast_rules` (**9-35s**) and `every_order_past_a_shared_hop_keeps_the_multicast_rules` (**4-10s**), plus `route::tests::multicast::the_debounce_outlasts_a_failure` (**7-25s**): exhaustive state-space searches running unoptimized at `opt-level = 0`.
- `moq-net::integration publisher_accounting::parity::copies_read_as_the_source_after_expiry` (**13-29s**, plus 4 sibling parity tests at 4-6s each) and `mesh_sweep::seeded_meshes_hold_the_route_rules` (**11-23s**): exhaustive exploration and simulation sweeps running unoptimized at `opt-level = 0`.

Implementation steps:

1. **Optimize `kla` in `[profile.dev]` (`Cargo.toml`)**: add `[profile.dev.package.kla] opt-level = 3` (matching the existing `sonora`, `rubato`, and `zlib-rs` overrides in `Cargo.toml:287-317`) and measure the speedup on every `kla`-backed state-machine test in `moq-net` and `kixel-net`.
2. **Eliminate real-time backoff wait in `rtsp::every_rtsp_session_is_a_fresh_broadcast`**: allow tests to inject a short RTSP reconnect backoff (e.g., via CLI/config option or test env knob consumed by the reconnect loop, never sleeping seconds in the happy test path), targeting **16.25s -> <1s** while preserving the 3-session identity-uniqueness assertion (confirming a broken reconnect/reused identity still fails the test).
3. **Speed up the top exhaustive search & sweep tests (`kixel-net` `multicast_search`/`multicast`, `moq-net` `publisher_accounting` + `mesh_sweep`)**:
   - Profile each of those 5 tests (`perf` / per-step timing) to separate `-O0` overhead (hashing/cloning/DFS state dedup, `hashbrown`/`rustc-hash`/`im` or `BTreeMap` debug checks) from algorithmic waste (redundant canonical states, repeated allocations, or unoptimized third-party helper crates such as `proptest` / `rand` / `kla`).
   - Add targeted `[profile.dev.package.<dep>] opt-level = 3` overrides for any pure-compute third-party hot crates and eliminate redundant per-state allocations/clones inside the test explorers (e.g., state canonicalization / scratch buffers / faster hashing) so each test runs in **<2s** without reducing the explored state space or case count.
   - Audit the next ~15 tests in the 2-5s bucket (`moq-cli::integration report::*`/`import::*`, `moq-relay::integration quic_sim::*`/`refusals::*`, `moq-gst` reconnect test) for any similar wall-clock waits or `-O0` hot loops and fix obvious wins in the same pass.
4. **Verify**: record before/after per-test times and total `nextest` slot-seconds for the affected binaries, and verify identical explored state counts (`stats.distinct`, explored states, seeds) before and after.

Public API: none. Wire: none.

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
- [Prune and consolidate rs/moq-net unit and integration tests](/quest/0.22.0/prune-tests/moq-net.md) - owns `a_sparse_live_track_keeps_a_bounded_record` and test-suite pruning
