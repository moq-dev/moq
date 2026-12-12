# [L] Prune the rest of rs/moq-net's tests that other checks already prove

## Goal

Cut test CPU and lines in `moq-net` by deleting unit tests added during mutation testing or for individual bugs where existing model, property, fuzz, or kept unit checks already guard the same behavior. Keep coverage of distinct cases by consolidating duplicated version and scenario permutations into table-driven or property suites, and shrink redundant cases in the heavy integration sweeps. Keep a unit test when it is the only check for an observable behavior: a shared code path, or killing the same mutants, is not by itself evidence of overlap.

Non-goals: changing `moq-net`'s public API, wire protocol, or runtime semantics; weakening `kla` proofs, fuzzers, or `resume_model.rs`.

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

For the integration sweeps, use the same matrix with the seeds as candidates, over mutants of the `kixel-net` route code and of the `moq-net` code each sweep drives above the router (fetch, late join, `lite/subscriber` routing), since two seeds can kill the same route mutants while exercising different behavior above it: `route_audit::failures::failures_at_one_instant` (8 seeds), `route_failover::live_mesh_link_failure_keeps_presence_p*` (5 publishers), and `catalog_churn` (32 seeds per version). Keep the seeds and publishers that kill distinct mutants, and move the rest to Nightly's `test route-sweep`, following `mesh_withdraw::random_meshes_retract_once`.

Report before/after test compile time, test CPU, test count, test lines, and production line coverage in `## Validation`, as the [epic](/quest/0.22.0/prune-tests/README.md) requires, using `cargo llvm-cov nextest` with the timed runs' features (`fuzz` enables `async` in `moq-net`). If route unit tests change, report these measurements for `kixel-net` too. A campaign over a 1,000-mutant module took about four hours on a shared 20-core host: run campaigns in parallel and resumably.

Public API: none. Wire: none.

## Waiting

- Maintainer: how should the seeded integration sweeps (`catalog_churn`'s 32 seeds per version, `failures_at_one_instant`'s 8, the five `live_mesh_link_failure_keeps_presence_p*` publishers) shrink? A seed of a random op stream has no identity worth selecting, and mutant kills cannot express ordering or interleaving, so ranking seeds by a kill matrix is a weak proxy that costs hours of campaign per module. [moq-dev/moq#11319](https://github.com/moq-dev/moq/pull/11319)'s review tiebreaker recommended the first option, done before the remaining unit-test modules because the integration suite holds most of the crate's test CPU.
  - Seed knob and Nightly (Recommended) - give each sweep `mesh_withdraw`'s `MOQ_ROUTE_SEED`/`MOQ_ROUTE_CASES` settings, lower the gate default to a CPU budget, add the tests to `test/route-sweep.sh` so Nightly runs fresh seeds, and pin any seed that ever found a bug as a named test from its shrunk ops
  - Kill matrix over the seeds - keep the seeds that kill distinct `kixel-net` and `moq-net` mutants and move the rest to Nightly, as the Plan says now
