# [L] Consolidate rs/kuic white-box and scenario tests onto sim, path_schedules, klaw, and Kani

## Goal

Cut ~32k LoC (~63% of `rs/kuic`'s 50.5k test LoC, 1,278 tests) by folding single-scenario and white-box stream/path unit tests into `tests/sim.rs` and `tests/path_schedules.rs` alongside `kuic`'s existing `klaw` models, 24 Kani proofs, and 7 fuzz targets, halving `kuic` and `kuic-many` PR test time.

Non-goals: weakening any `klaw` model (`cid_queue/model.rs`, `connection/cid_state.rs` `mod model`, `connection/send_buffer/model.rs`, `tests/recovery_model.rs`, `lease/model.rs`, `recv/model.rs`, `streams/model.rs`, `paths/model.rs`, keeping all their `mod model;` declarations and helpers intact), Kani proofs, fuzz targets, `quic-sim`, `quic-interop`, or `kuic`'s QUIC wire semantics.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ consolidate `rs/kuic` tests directly onto behavioral simulation and formal checks (no `cargo-mutants`).

Approach:

1. **Stream state white-box tests** (`rs/kuic/src/connection/streams/state.rs:2145-7051`, 4,908 LoC, 125 inline tests):
   - Delete tests whose flow-control, eviction, reset, credit, and leasing invariants are already proved by `lease/model.rs` (781L), `recv/model.rs` (166L), `streams/model.rs` (150L), and `stream.rs` Kani proofs.
   - Delete the test-only `#[cfg(test)] pub(super) scans: usize` instrumentation field on `StreamsState` (`state.rs:198`) unless an observable complexity bound requires keeping a single dedicated regression test.
2. **Connection & multipath scenario piles** (`rs/kuic/src/tests/mod.rs` 9,303L/227 tests, `path_lifecycle.rs` 4,703L/108 tests, `multipath.rs` 1,554L/42 tests, `probe.rs` 1,640L/31 tests, `frame.rs` 1,741L, `connection/spaces.rs` 1,614L):
   - Extend `tests/sim.rs` and `tests/path_schedules.rs` with any missing fault actions (reset-stream-at, path abandon/rebind, key-update, idle timeout, flow-control block) so the seeded simulators exercise them across random schedules.
   - Delete redundant single-case tests covered by the simulators, Kani proofs (`frame`, `packet`, `range_set`, `paths`, `keep_alive`, `spaces`, `token`, `transport_parameters`, `varint`), and fuzzers, keeping only distinct RFC edge-case regressions not expressible in the simulators and tests named by `just rs quic-sim` or `sh/gh/nightly.sh`.
   - **30-day empirical `"good tests"` guardrails (KEEP)**: preserve `tests::sim::handshake_reordered_server_flight` (caught a real regression in Queue [50688270384](https://github.com/moq-dev/moq/actions/runs/50688270384)), `tests::unacked::unacknowledged_distance_closes` (`rs/kuic/src/tests/unacked.rs:19`, unacknowledged packet-number distance close check), `packet::tests::pn_encode`, `fuzz::connection::failover::tests::runs_deliver`, and `tests::probe::competing_cubic` (caught bugs in `azure-x64` sessions).
3. **Validation**: run `just ci` (including `just rs kuic-many`) and `just rs quic-sim` smoke, reporting before/after test LoC, test count, `kuic` + `kuic-many` runtime, and coverage in `## Validation`.

Public API: none. Wire: none.
