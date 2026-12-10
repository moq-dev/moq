# Prune and consolidate redundant unit tests

## Goal

Substantially reduce redundant unit and integration test bloat across the highest-volume test suites (`rs/moq-net`, `js/net`, and transport/relay crates; `rs/moq-mux` and `test/ts` pruning lives in sibling [prune-tests-moq-mux-ts](/quest/0.22.x/prune-tests-moq-mux-ts.md) behind `kodecs-mpegts`) by consolidating duplicated scenario and version permutations into table-driven/property suites and deleting redundant historical regression tests whose invariants are already proved by `kla` state-machine checks, TypeScript BFS models, fuzzers, or property tests.

Non-goals: weakening `kla` state-machine proofs, TypeScript BFS models, remaining `.tla` specs (`rs/moq-net/verify/`, `js/*/verify/`) before their `kla` or TypeScript BFS replacement lands, fuzzers, property/model tests (`resume_model.rs`, etc.), or cross-language interop tests; dropping any shipped container, gateway, or protocol feature.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` codebase pruning):

- Scope: ✅ both non-breaking shrinkage and selected feature/compat cuts (rejected: non-breaking cuts only; breaking feature/compat cuts only; drop).
- Test pruning guardrail: ✅ keep all `kla`/TS-BFS formal models (and each remaining `.tla` spec until its `kla` or TS-BFS replacement lands and covers the same model), fuzzers, property/model tests, and interop tests intact; consolidate top-crate unit tests into table-driven/property suites AND explicitly delete historical per-bug regression unit tests whose invariant is already proved by formal/property tests even if minor helper lines lose coverage (updated 2026-12-07 to match the retirement of `.tla` specs into `kla` / TS BFS and to drop arbitrary LOC percentage targets in favor of before/after runtime and CI-slot benchmarks; rejected: holding strict ~1% line coverage everywhere; keeping arbitrary LOC targets; leaving test volume as-is).
- Containers and gateways: ✅ keep all containers and gateways intact and prune MPEG-TS test bloat (`rs/moq-mux/src/container/ts` 40.5k test lines + `test/ts` 12.0k) rather than dropping formats or gateways (rejected: dropping MPEG-TS/SRT/RTSP/MKV/FLV/RTMP; keeping only fMP4).

Each child PR must run and report before/after benchmarks of test compile time, test runtime/slot time under `quest gate`, test LOC, and production line coverage (from `just rs coverage` or `just js coverage`), and confirm every remaining test uses mocked time where applicable (`AGENTS.md` / `quest context`).

This epic has no work of its own beyond its three child quests (`js-net`, `moq-net`, `transport-and-relay`) and completes when they merge (`rs/moq-mux` and `test/ts` pruning is tracked separately in [prune-tests-moq-mux-ts](/quest/0.22.x/prune-tests-moq-mux-ts.md)).

## Related

- [Audit test coverage](/quest/m3/audit-tests.md) - tracks coverage baselines after pruning
