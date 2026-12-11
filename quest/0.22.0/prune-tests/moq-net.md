# [L] Prune rs/moq-net tests that other checks already prove

## Goal

Cut test CPU and lines in `moq-net` and its `kixel-net` route code by deleting unit tests added during mutation testing or for individual bugs where existing model, property, or fuzz checks already guard the same behavior. Keep coverage of distinct cases by consolidating duplicated version and scenario permutations into table-driven or property suites, and shrink redundant cases in the heavy integration sweeps.

Non-goals: changing `moq-net`'s public API, wire protocol, or runtime semantics; weakening `kla` proofs, fuzzers, or `resume_model.rs`.

## Plan

[moq-dev/moq#11278](https://github.com/moq-dev/moq/pull/11278) landed the first slice (sparse live track record test, withdrawal mesh seeds, late tail rounds, parallel halves for the parity expiry check and mesh sweep). What it found:

- An exact-body scan of all 4,669 `moq-net` tests (string literals normalized) found no copy-pasted scenario. Most version-suffixed tests already share helpers. Compare what the tests exercise, including permutations with different bodies.
- Test CPU (`just rs test -p moq-net --features fuzz`, about 206 s summed after the first slice) is concentrated in the integration suite: `route_audit` (27 tests, about 35 s), `publisher_accounting` (21 s, all of it the `parity` `kla` check), `route_failover` (19 s, 11 s of it the five production-mesh publishers), `mesh_sweep`, `route_race`, `catalog_churn` (32 seeds per version), and `route_health`.

For each candidate, identify the behavior its assertions guard. Name the retained check and verify that its inputs reach the relevant case and its assertions would catch the regression. Keep a unit test when it is the only check for an observable behavior. A shared code path alone is insufficient evidence of overlap.

1. Start with `model/resume/test.rs` and `model/track/` against `resume_model.rs`, `gaps_model.rs`, `spans_model.rs`, and the track properties. Compare `rs/kixel-net/src/route/` tests against the route algebra checks, mesh properties, and failover checks. For the `lite/` and `ietf/` publisher and subscriber tests, inspect the lite accounting models and the session, ingest, and codec fuzz targets and their regression inputs. Check the protocol versions and outcomes each check actually asserts.
2. Review `route_audit::failures::failures_at_one_instant` (8 seeds, about 10 s), `route_failover::live_mesh_link_failure_keeps_presence_p*` (5 publishers), and `catalog_churn` (32 seeds per version). Keep fixed cases for distinct failure sequences, mesh positions, or catalog transitions. Where cases repeat those behaviors, reduce the fixed set and move broader seeded exploration to Nightly's `test route-sweep` where it fits, following `mesh_withdraw::random_meshes_retract_once`.
3. Report before/after test compile time, summed test time and wall under `quest gate`, test count, test lines, and production line coverage in `## Validation`, as the [epic](/quest/0.22.0/prune-tests/README.md) requires. Use `cargo llvm-cov nextest` with the same features as the timed test runs (`fuzz` enables `async` in `moq-net`). If route unit tests change, report these measurements for `kixel-net` too.

Public API: none. Wire: none.
