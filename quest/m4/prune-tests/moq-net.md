# [L] Prune and consolidate rs/moq-net unit and integration tests

## Goal

Cut ~40% to 50% of `rs/moq-net`'s ~217k lines of unit and integration tests by collapsing duplicated version and scenario permutations into parameterized/property tests and deleting historical per-bug regression unit tests whose invariants are already proved by TLA+ models (`rs/moq-net/verify/`), fuzzers (`rs/moq-net/src/fuzz`), or property tests (`resume_model.rs`), without regressing behavioral safety or weakening TLA+/fuzz/interop coverage.

Non-goals: changing `moq-net`'s public API, wire protocol, or runtime semantics; deleting TLA+ specs, fuzzers, or `resume_model.rs`.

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

1. Start with `resume.rs`, `route/`, `track.rs`, and `lite/`/`ietf/` publisher and subscriber tests (where mutant-killing and copy-pasted per-version test cases accumulated most densely).
2. Merge duplicated per-version or per-case tests into parameterized helpers/tables, and delete narrow per-bug unit tests whose invariant is already covered by `verify/` TLA+ specs, `resume_model.rs`, fuzzers, or another broader test (accepting minor helper-line coverage drops when the invariant is proved elsewhere).
3. Coordinate with [split-moq-net-tests](/quest/m3/split-moq-net-tests.md): if that quest has already moved suites into `rs/moq-net-tests/`, prune them there.
4. Report before/after test LOC, `moq-net` coverage, and `cargo nextest run -p moq-net` runtime in `## Validation`.

Public API: none. Wire: none.

## Related

- [Split moq-net unit tests out of rs/moq-net/src](/quest/m3/split-moq-net-tests.md) - may move these inline test modules into `rs/moq-net-tests` beforehand
- [Retire cargo-mutants workflow, config, and scripts](/quest/m0/nightly/retire-mutants.md) - removes the mutant gate on `route/` and `resume.rs`
