# [S] Optimize the top slow Rust tests without weakening PR-gate coverage

## Goal

Cut the ~200+ test-slot seconds and 16.25s single-test wall bottleneck spent in the slowest non-pruned Rust tests (`moq-cli::integration rtsp::every_rtsp_session_is_a_fresh_broadcast`, `kixel-net` `multicast_search`, `moq-net` `publisher_accounting`, and `moq-net` `mesh_sweep`) by 5-10x while preserving full PR-gate search depth and behavioral assertions.

Non-goals: weakening exhaustive search bounds or moving PR-gate invariants to Nightly; pruning `rs/moq-net` test volume or shrinking `a_sparse_live_track_keeps_a_bounded_record` (already owned by [prune-tests/moq-net](/quest/0.22.0/prune-tests/moq-net.md)).

## Plan

Decided 2026-12-10 (maintainer, `/quest-plan` 10x dev CPU):

- ✅ Keep full PR-gate search depth and optimize the hot test paths (`[profile.dev.package.kla] opt-level = 3` for `publisher_accounting`, profile-driven optimization of the in-tree search/sweep explorers, and profiling + fixing the dominant wait in the 16.25s RTSP integration test) rather than dropping PR-gate coverage (rejected: shrinking PR-gate search depth to Nightly; leaving slow tests solely to `swole test` caching).

Baseline (2026-12-10 audit of all 15,835 tests in run `48681438527`, 905.4 test-slot seconds total; 90 tests = 0.6% consume 38.9% / 351.6s):

- `moq-cli::integration rtsp::every_rtsp_session_is_a_fresh_broadcast` (`rs/moq-cli/tests/integration/rtsp.rs:131`): **16.25s** on every `moq-cli` run (single-test critical path even on a 2-crate `moq-transcode` PR). `rs/moq-cli/src/rtsp.rs:13,41-47` sleeps only 1s on `BACKOFF_INITIAL` and continues immediately on a timeline jump, so backoff accounts for at most ~1s of the 16.25s; the dominant wait lives elsewhere (catalog finish, session teardown, relay/child startup, or RTP pacing/timeouts) and must be profiled first.
- `kixel-net route::tests::multicast_search::every_order_on_a_triangle_keeps_the_multicast_rules` (**9-35s**) and `every_order_past_a_shared_hop_keeps_the_multicast_rules` (**4-10s**), plus `route::tests::multicast::the_debounce_outlasts_a_failure` (**7-25s**): hand-rolled exhaustive state-space searches over `std` collections running unoptimized at `opt-level = 0`.
- `moq-net::integration publisher_accounting::parity::copies_read_as_the_source_after_expiry` (**13-29s**, plus 4 sibling parity tests at 4-6s each, backed by `kla`) and `mesh_sweep::seeded_meshes_hold_the_route_rules` (**11-23s**, `kio::clock::sim`): exhaustive exploration and simulation sweeps running unoptimized at `opt-level = 0`.

Implementation steps:

1. **Profile the 16.25s RTSP integration test first (`rs/moq-cli/tests/integration/rtsp.rs:131`)**:
   - Instrument timestamps around each phase of `every_rtsp_session_is_a_fresh_broadcast` (relay start, `moq` subprocess start, first/second/third PLAY, `finished()`, `session.close()`, teardown) to find where the ~15s outside `BACKOFF_INITIAL` actually goes.
   - Fix the dominant wait at its root cause (e.g., idle/EOF detection, teardown/catalog-finish timeout, or test fixture pacing — adding a backoff override only if profiling shows the 1s sleep is still the main bottleneck afterward), targeting **16.25s -> <1-2s** while preserving the 3-session identity-uniqueness assertion (verifying a broken reconnect/reused identity still fails the test).
2. **Optimize `kla` in `[profile.dev]` (`Cargo.toml`)**: add `[profile.dev.package.kla] opt-level = 3` (matching the existing `sonora`, `rubato`, and `zlib-rs` overrides in `Cargo.toml:287-317`) and measure its speedup on `moq-net`'s `kla`-backed state-machine tests (`publisher_accounting::parity::*`).
3. **Profile and speed up the top exhaustive search & sweep tests (`kixel-net` `multicast_search`/`multicast`, `moq-net` `publisher_accounting` + `mesh_sweep`)**:
   - Profile each of those 5 tests (`perf` / per-step timing) to separate `-O0` overhead (hashing/cloning/DFS state dedup, `BTreeMap`/collection checks) from algorithmic waste (redundant canonical states, repeated allocations, or unoptimized third-party helper crates).
   - Add targeted `[profile.dev.package.<dep>] opt-level = 3` overrides for any pure-compute third-party hot crates and eliminate redundant per-state allocations/clones inside the in-tree test explorers (e.g., state canonicalization, scratch buffers, faster hashing) so each test runs in **<2-3s** without reducing the explored state space or case count.
   - Audit the next ~15 tests in the 2-5s bucket (`moq-cli::integration report::*`/`import::*`, `moq-relay::integration quic_sim::*`/`refusals::*`, `moq-gst` reconnect test) for any similar wall-clock waits or `-O0` hot loops and fix obvious wins in the same pass.
4. **Verify**: record before/after per-test times and total `nextest` slot-seconds for the affected binaries, and verify identical explored state counts (`stats.distinct`, explored states, seeds) before and after.

Public API: none. Wire: none.

## Related

- [Cut development and merge-queue CPU 10x](/quest/0.22.0/dev-cpu/README.md) - parent epic
- [Prune and consolidate rs/moq-net unit and integration tests](/quest/0.22.0/prune-tests/moq-net.md) - owns `a_sparse_live_track_keeps_a_bounded_record` and test-suite pruning
