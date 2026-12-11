# [L] Prune rs/moq-net tests that other checks already prove

## Goal

Cut `rs/moq-net`'s remaining test CPU and lines by consolidating duplicated version and scenario permutations into table-driven or property suites, deleting per-bug regression unit tests whose invariants `kla` state-machine checks, fuzzers (`rs/moq-net/src/fuzz`), or property tests (`resume_model.rs`) already prove, and shrinking the remaining heavy integration sweeps, without regressing behavioral safety or weakening formal, fuzz, or interop coverage.

Non-goals: changing `moq-net`'s public API, wire protocol, or runtime semantics; weakening `kla` proofs, fuzzers, or `resume_model.rs`.

## Plan

[moq-dev/moq#11278](https://github.com/moq-dev/moq/pull/11278) landed the first slice (sparse live track record test, withdrawal mesh seeds, late tail rounds, parallel halves for the parity expiry check and mesh sweep). What it found:

- An exact-body scan of all 4,669 `moq-net` tests (string literals normalized) found no copy-pasted scenario, and version-suffixed test names are few and mostly already thin wrappers over shared helpers. The scan cannot see permutations that differ in more than a literal, so consolidation stays in scope: look for near-duplicate bodies (for example by diffing tests that share a helper and a scenario name) and fold them into tables.
- Test CPU (`just rs test -p moq-net --features fuzz`, about 206 s summed after the first slice) is concentrated in the integration suite: `route_audit` (27 tests, about 35 s), `publisher_accounting` (21 s, all of it the `parity` `kla` check), `route_failover` (19 s, 11 s of it the five production-mesh publishers), `mesh_sweep`, `route_race`, `catalog_churn` (32 seeds per version), and `route_health`.

Remaining work, each cut naming the test that still covers the behavior and showing a broken variant (mutant) the remaining suite still fails:

1. `route_audit::failures::failures_at_one_instant` (8 seeds, about 10 s), `route_failover::live_mesh_link_failure_keeps_presence_p*` (5 publishers), and `catalog_churn` (32 seeds): find mutants the full set kills, then cut to the cases that still kill them, moving fresh seeds to Nightly's `test route-sweep` where a sweep fits (as `mesh_withdraw::random_meshes_retract_once` now does). The obvious `kixel-net` route mutants (dropping the closed-session floor or the dead-relay check in `Here::arrive`) fail none of `route_audit::failures`, so look for mutants in `moq-net`'s own failover paths.
2. `model/resume/test.rs` (357 tests) against `resume_model.rs`, and the `lite/`/`ietf/` publisher and subscriber unit tests against `lite::accounting_model` and the fuzzers: delete a test only when a mutation run (`cargo mutants` scoped to the module it targets, through `quest gate`) kills the same mutants without it.
3. Report before/after test compile time, summed test time and wall under `quest gate`, test count, test lines, and `moq-net` production line coverage (from `just rs coverage`, with the `async` and `fuzz` features the changed tests need) in `## Validation`, as the [epic](/quest/0.22.0/prune-tests/README.md) requires.

Public API: none. Wire: none.
