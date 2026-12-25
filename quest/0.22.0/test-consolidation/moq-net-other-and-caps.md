# [M] Consolidate uncovered rs/moq-net/src/ modules and parameterize 32 MiB/MAX_GAPS test caps

## Goal

Cut ~11k LoC and ~30 slot-seconds from `rs/moq-net/src/` by consolidating the uncovered non-`model/`/`lite/`/`ietf/` test modules (`reconnect/tests.rs`, `stats/tests.rs`, and `coding`/`path`/`transport` unit piles) and parameterizing two hardcoded production-constant allocation loops in `model/group/test.rs` and `model/track/test.rs`.

Non-goals: pruning or consolidating the broader `src/model/` or `src/lite/` unit test piles beyond those two cap-loop parameterizations (owned by [prune-tests/moq-net](/quest/0.24/prune-tests/moq-net.md)), touching `src/ietf/` or `tests/integration/` (owned by [moq-net-integration-and-ietf](/quest/0.22.0/test-consolidation/moq-net-integration-and-ietf.md)), or weakening any `klaw` model (`session/tests/idle_model.rs` including its internal fault self-checks, `session/tests/lifecycle_model.rs`, `transport/open/model.rs`, `model/record/pressure_model.rs`) or Kani/Verus proof.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` empirical test audit): ✅ consolidate the uncovered 20.8k LoC of `rs/moq-net/src/` outside `model/`/`lite/`/`ietf/` and parameterize production-constant debug loops (`group/test.rs:1469-1536`, `track/test.rs:32018-32090`) in `0.22.0` (rejected: leaving these fast-payoff cuts unowned or deferring cap fixes to `0.24`).

Approach:

1. **Consolidate uncovered `rs/moq-net/src/` modules** (54 files, 20,796 test LoC, 594 tests):
   - `rs/moq-net/src/reconnect/tests.rs:1-3134` (81 tests, 39 `sleep` calls): trim repetitive state-ordering permutations already covered by `moq_net::reconnect::model` (which checks single-address event ordering without durations per `reconnect/model.rs:1-7`) and `moq-tokio`'s `connection::handover` `klaw` model into a concise behavioral suite (~800-1,000 LoC). **KEEP** coverage of the four areas `reconnect/model.rs:6-7` explicitly leaves to these tests (actual backoff durations/growth, jitter, redirect-loop scoring, and multi-address walks) plus credential-redaction (`dialing_never_logs_the_credential` at `reconnect/tests.rs:1787`).
   - `rs/moq-net/src/stats/tests.rs` (126 `default()`/`to_string()` hits) and `src/{coding,path,transport}/` unit piles: collapse repetitive field/display/round-trip unit cases into declarative tables and property tests, keeping all Kani proofs (`varint`, `Decoder`) and `klaw` models (`session/tests/idle_model.rs` which caught wake-stranding bugs in 2 Nightly `rs sweep` runs [51604982895](https://github.com/moq-dev/moq/actions/runs/51604982895) and [51356372413](https://github.com/moq-dev/moq/actions/runs/51356372413), `session/tests/lifecycle_model.rs`, `transport/open/model.rs`) intact.
2. **Parameterize production-constant debug loops** (~18 slot-s cut, zero assertions lost):
   - `rs/moq-net/src/model/group/test.rs:1469-1536` (`empty_frames_shed_by_their_slots` 5.82 s, `frames_shed_only_what_a_growing_log_needs`, `empty_frame_batches_shed_by_their_slots`, ~11 s total): these write >1,000,000 frames in debug mode solely to cross hardcoded `MAX_CACHE_BYTES = 32 MiB`. Keep **every** assertion (note `frames_shed_only_what_a_growing_log_needs` is an empirically proven `"good test"` that caught a real `group/store.rs` bug!), verify `MAX_CACHE_BYTES` once, and run the shedding tests against a test-scoped small byte cap (e.g., 64 KiB) via `#[cfg(test)]` constructor/helper without adding public API.
   - `rs/moq-net/src/model/track/test.rs:32018-32090` (`a_long_backlog_leaves_no_open_gap` 7.15 s at `MAX_GAPS * 7 / 4` = 7,168 groups, `unnamed_gaps_in_a_backlog_end_its_reader` at `3 * MAX_GAPS` = 12,288 groups): parameterize the test gap limit via `#[cfg(test)]` helper rather than inserting thousands of groups against production `MAX_GAPS = 4096` in debug mode, keeping one constant check on production defaults. For `a_long_backlog_leaves_no_open_gap`, scale `MAX_FINAL_RUNS` (`rs/moq-net/src/model/track/drops.rs:8`, production `1024`) proportionally alongside `MAX_GAPS` so the backlog still exceeds both the reader's gap limit and the retained-skip cap (preserving the forgotten-skip accounting path), or keep `groups` strictly above `MAX_FINAL_RUNS`.
3. **Validation**: run `just ci` via `quest gate`, reporting before/after test LoC, test count, `moq-net` slot-seconds, and coverage in `## Validation`.

Public API: none. Wire: none.

## Related

- [Consolidate moq-net integration, ietf, and moq-net-tests without cargo-mutants](/quest/0.22.0/test-consolidation/moq-net-integration-and-ietf.md) - sibling quest owning `src/ietf/` and `tests/integration/`
- [Prune the rest of rs/moq-net's tests that other checks already prove](/quest/0.24/prune-tests/moq-net.md) - sibling quest owning `src/model/` and `src/lite/`
- [Shard black-box tests out of moq-net and moq-mux lib (test)](/quest/0.22.0/dev-velocity/shard-net-mux-tests.md) - complementary `moq-net` compile-time speedup
