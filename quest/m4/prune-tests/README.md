# Prune and consolidate redundant unit tests

## Goal

Substantially reduce the repository's ~842k lines of tests (43.8% of the 1.92M-line repo) across the highest-volume test suites (`rs/moq-net`, `rs/moq-mux` and `test/ts`, `js/net`, and transport/relay crates) by consolidating duplicated scenario and version permutations into table-driven/property suites and deleting redundant historical regression tests whose invariants are already proved by TLA+ models, fuzzers, or property tests.

Non-goals: deleting or weakening TLA+ specs (`verify/`), fuzzers, property/model tests (`resume_model.rs`, etc.), or cross-language interop tests; dropping any shipped container, gateway, or protocol feature.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` codebase pruning):

- Scope: ✅ both non-breaking shrinkage and selected feature/compat cuts (rejected: non-breaking cuts only; breaking feature/compat cuts only; drop).
- Test pruning guardrail: ✅ keep all TLA+ models, fuzzers, property/model tests, and interop tests intact; consolidate top-crate unit tests into table-driven/property suites AND explicitly delete historical per-bug regression unit tests whose invariant is already proved by TLA+/property tests even if minor helper lines lose coverage (rejected: holding strict ~1% line coverage everywhere; targeting only 3 outliers; leaving test volume as-is).
- Containers and gateways: ✅ keep all containers and gateways intact and prune MPEG-TS test bloat (`rs/moq-mux/src/container/ts` 40.5k test lines + `test/ts` 12.0k) rather than dropping formats or gateways (rejected: dropping MPEG-TS/SRT/RTSP/MKV/FLV/RTMP; keeping only fMP4).

Each child PR measures and reports before/after test LOC, production line coverage (from `just rs coverage` or `just js coverage`), and test runtime/slot time under `quest gate`, and confirms every remaining test uses mocked time where applicable (`AGENTS.md` / `quest context`).

This epic has no work of its own beyond its four child quests and completes when they merge.

## Related

- [Split moq-net unit tests out of rs/moq-net/src](/quest/m3/split-moq-net-tests.md) - orthogonal compile-time split of `moq-net` tests
- [Retire cargo-mutants workflow, config, and scripts](/quest/m0/nightly/retire-mutants.md) - removes the gate that drove mutant-killing unit test bloat
- [Audit test coverage](/quest/m3/audit-tests.md) - tracks coverage baselines after pruning
