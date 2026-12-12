# [L] Prune the rest of rs/moq-net's tests that other checks already prove

## Goal

Cut test CPU and lines in `moq-net` by deleting unit tests added during mutation testing or for individual bugs where kept tests, model, property, or fuzz checks already kill the same mutants, and shrink redundant cases in the heavy integration sweeps.

Non-goals: changing `moq-net`'s public API, wire protocol, or runtime semantics; weakening `kla` proofs, fuzzers, or `resume_model.rs`.

## Plan

[moq-dev/moq#11278](https://github.com/moq-dev/moq/pull/11278) trimmed the integration sweeps' first slice. [moq-dev/moq#11319](https://github.com/moq-dev/moq/pull/11319) pruned `model/resume/test.rs` (357 to 114 tests) and `kixel-net`'s `route::{relay,node}` unit tests (113 to 52 tests) by a mutation kill matrix; its description carries the scripts and the method:

1. List a module's cargo-mutants mutants (`cargo mutants --list --json`), put every one behind a `MUTANT=<id>` runtime switch (mutant schemata, rewritten with `syn`), and drop the ones that fail to type-check. One build then runs any mutant.
2. Per mutant, run the candidate test file as one libtest batch, then the retained checks (the module's models, then the crate's other unit tests) until one fails. Attribute hangs per test.
3. Keep a greedy cover of candidates over every mutant no retained check kills, plus every mutant more than five candidates kill (left unchecked against retained checks); delete the rest. Rebuild the switches on the pruned tree and confirm every mutant the old suite killed still dies.

Apply it to what remains, largest first:

- `model/track/test.rs` (781 tests, 27k lines) against the track properties, `gaps_model.rs`, `spans_model.rs`, and `resume_model.rs`; check [moq-dev/moq#11096](https://github.com/moq-dev/moq/pull/11096) first, which rewrites the track state the file drives.
- `model/origin/tests.rs` (294 tests) and `model/group/test.rs`.
- The `lite/` and `ietf/` publisher and subscriber tests against the lite accounting models and the session, ingest, and codec fuzz targets.

For the integration sweeps, use the same matrix over `kixel-net` route mutants with the seeds as candidates: `route_audit::failures::failures_at_one_instant` (8 seeds), `route_failover::live_mesh_link_failure_keeps_presence_p*` (5 publishers), and `catalog_churn` (32 seeds per version). Keep the seeds and publishers that kill distinct mutants, and move the rest to Nightly's `test route-sweep`, following `mesh_withdraw::random_meshes_retract_once`.

Report before/after test compile time, test CPU, test count, test lines, and production line coverage in `## Validation`, as the [epic](/quest/0.22.0/prune-tests/README.md) requires, using `cargo llvm-cov nextest` with the timed runs' features (`fuzz` enables `async` in `moq-net`). A campaign over a 1,000-mutant module took about four hours on a shared 20-core host: run campaigns in parallel and resumably.

Public API: none. Wire: none.
