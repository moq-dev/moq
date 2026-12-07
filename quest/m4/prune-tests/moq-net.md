# [L] Prune and consolidate rs/moq-net unit and integration tests

## Goal

Consolidate and prune redundant `rs/moq-net` unit and integration tests (~217k test lines at baseline) by collapsing duplicated version and scenario permutations into parameterized/property tests and deleting historical per-bug regression unit tests whose invariants are already proved by `kla` state-machine checks, fuzzers (`rs/moq-net/src/fuzz`), or property tests (`resume_model.rs`), without regressing behavioral safety or weakening formal/fuzz/interop coverage.

Non-goals: changing `moq-net`'s public API, wire protocol, or runtime semantics; weakening `kla` proofs, fuzzers, or `resume_model.rs`.

## Plan

Baseline (2026-11-28): `rs/moq-net` holds 216,638 test/bench/fuzz lines (59.1% of the 366k-line crate), concentrated in:

- `src/model/track.rs` (25,411 test lines)
- `src/ietf/publisher.rs` (15,073) and `src/ietf/subscriber.rs` (12,193)
- `src/model/resume.rs` (12,805, heavily inflated by mutant-killing tests)
- `src/lite/publisher.rs` (10,635) and `src/lite/subscriber.rs` (9,017)
- `src/model/origin.rs` (10,094)
- `src/route/` (18,870)
- `tests/integration/` (39,836)

Approach (following the [epic](/quest/m4/prune-tests/README.md) guardrails decided 2026-11-28):

1. Start with `model/resume/test.rs`, the `route/` tests, `model/track/test.rs`, and the `lite/`/`ietf/` publisher and subscriber test files (where mutant-killing and copy-pasted per-version test cases accumulated most densely).
2. Merge duplicated per-version or per-case tests into parameterized helpers/tables, and delete narrow per-bug unit tests whose invariant is already covered by `kla` state-machine proofs, `resume_model.rs`, fuzzers, or another broader test (accepting minor helper-line coverage drops when the invariant is proved elsewhere).
3. Coordinate with [split-moq-net-tests](/quest/m3/split-moq-net-tests.md): if that quest has already moved suites into `rs/moq-net/tests/` or `rs/moq-net-tests/`, prune them there.
4. Benchmark and report before/after compile time, `cargo nextest run -p moq-net` runtime, test LOC, and `moq-net` coverage in `## Validation`.
5. **Shrink `a_sparse_live_track_keeps_a_bounded_record` (folded 2026-12-02 from [moq-dev/moq#10255](https://github.com/moq-dev/moq/issues/10255)):** `rs/moq-net/src/model/track/test.rs` currently drives `GROUPS = 2000` across 5 reader modes x 2 producer paths x 2 configs (40,000 groups, 18 to 26 s on every merge-queue run). Scale down `GROUPS`, pool capacity, and freshness window together while verifying via a control/mutation check that disabling retirement or debt folding still fails the bound assertions across all modes and paths.

Public API: none. Wire: none.

## Closes

- [#10255](https://github.com/moq-dev/moq/issues/10255)

## Related

- [Move moq-net's black-box unit tests into external test crates](/quest/m3/split-moq-net-tests.md) - may move some of these suites into `rs/moq-net/tests` or `rs/moq-net-tests` beforehand
