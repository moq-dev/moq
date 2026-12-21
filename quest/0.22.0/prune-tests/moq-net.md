# [L] Prune the rest of rs/moq-net's tests that other checks already prove

## Goal

Cut test CPU and lines in `moq-net` by deleting unit tests added during mutation testing or for individual bugs where existing model, property, fuzz, or kept unit checks already guard the same behavior. Keep coverage of distinct cases by consolidating duplicated version and scenario permutations into table-driven or property suites, and shrink redundant cases in the heavy integration sweeps. Keep a unit test when it is the only check for an observable behavior: a shared code path, or killing the same mutants, is not by itself evidence of overlap.

Non-goals: changing `moq-net`'s public API, wire protocol, or runtime semantics; weakening `klaw` proofs, fuzzers, or `resume_model.rs`.

## Plan

[moq-dev/moq#11278](https://github.com/moq-dev/moq/pull/11278) trimmed the integration sweeps' first slice. [moq-dev/moq#11319](https://github.com/moq-dev/moq/pull/11319) pruned `model/resume/test.rs` (357 to 211 tests) and `kixel-net`'s `route::{relay,node}` unit tests (113 to 61 tests) by a mutation kill matrix; its description carries the scripts and the method:

1. Classify the candidates first. Multi-case sweeps (permutation walks, seeded loops) count as retained checks, not candidates: cargo-mutants' operators cannot express ordering, wakeup, or interleaving regressions, so a cover over them undervalues sweeps. Hold back by hand any test that asserts a bound (record or memory size, charge weight), a wakeup or re-park, or a wall-clock deadline, and any test another file names (a skill, a quest, a `Mirrors the Rust` comment in `js/`, or a kept test's doc).
2. List the module's cargo-mutants mutants (`cargo mutants --list --json`), put every one behind a `MUTANT=<id>` runtime switch (mutant schemata, rewritten with `syn`), and drop the ones that fail to type-check. One build then runs any mutant.
3. Per mutant, run the candidates as one libtest batch, then the retained checks (the module's models and sweeps, then the crate's other unit tests) until one fails. Attribute hangs per test.
4. Keep a greedy cover of candidates over every mutant no retained check kills, plus every mutant more than five candidates kill (left unchecked against retained checks).
5. cargo-mutants never deletes a statement or a call argument, so cover lines too: run the crate under `cargo llvm-cov` before and after, take every production line only deleted tests reached, and restore a greedy cover of deleted tests over those lines (per-test coverage from an instrumented binary, one profile per test).
6. Rebuild the switches on the pruned tree and confirm every mutant the old suite killed still dies.

Apply it to what remains, largest first:

- `model/track/test.rs` (781 tests, 27k lines) against the track properties, `gaps_model.rs`, `spans_model.rs`, and `resume_model.rs`; check [moq-dev/moq#11096](https://github.com/moq-dev/moq/pull/11096) first, which rewrites the track state the file drives.
- `model/origin/tests.rs` (294 tests) and `model/group/test.rs`.
- The `lite/` and `ietf/` publisher and subscriber tests against the lite accounting models and the session, ingest, and codec fuzz targets.

Decided 2026-12-11 (maintainer, /quest-run): Give each seeded integration sweep (`route_audit::failures::failures_at_one_instant`, `route_failover::live_mesh_link_failure_keeps_presence_p*`, and `catalog_churn`) the `MOQ_ROUTE_SEED` and `MOQ_ROUTE_CASES` settings used by `mesh_withdraw::random_meshes_retract_once`. Lower the default case count on PRs and add the sweeps to `test/route-sweep.sh` so Nightly runs fresh seeds. Preserve any bug found by a seed as a named regression test using the minimized operations. Rejected ranking seeds by mutation because mutant kills miss ordering and interleaving bugs.

Report before/after test compile time, test CPU, test count, test lines, and production line coverage in `## Validation`, as the [epic](/quest/0.22.0/prune-tests/README.md) requires, using `cargo llvm-cov nextest` with the timed runs' features (`_fuzz` enables `async` in `moq-net`). If route unit tests change, report these measurements for `kixel-net` too. A campaign over a 1,000-mutant module took about four hours on a shared 20-core host: run campaigns in parallel and resumably.

Progress in this PR: converted the two genuinely seeded integration sweeps, `route_audit::failures::failures_at_one_instant` and `catalog_churn`, to `MOQ_ROUTE_SEED` and `MOQ_ROUTE_CASES`, and added them to `test/route-sweep.sh` at 1/20 scale under the `sweep` profile. The route sweep keeps 500 cases for the existing fast mesh and anycast checks and runs the new full-session sweeps with 25 cases by default. `route_failover::live_mesh_link_failure_keeps_presence_p*` remains five fixed PR checks because it tests fixed publishers on the 34-relay production topology. The remaining module slices still require the mutation and coverage campaign described above.

Public API: none. Wire: none.
