# [L] Prune the rest of rs/moq-net's tests that other checks already prove

## Goal

Cut test CPU and lines in `moq-net` by deleting unit tests added during mutation testing or for individual bugs where existing model, property, fuzz, or kept unit checks already guard the same behavior. Keep coverage of distinct cases by consolidating duplicated version and scenario permutations into table-driven or property suites, and shrink redundant cases in the heavy integration sweeps. Keep a unit test when it is the only check for an observable behavior: a shared code path, or killing the same mutants, is not by itself evidence of overlap.

Non-goals: changing `moq-net`'s public API, wire protocol, or runtime semantics; weakening `klaw` proofs, fuzzers, or `resume_model.rs`.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` roadmap refocus): ✅ promote this quest out of `0.24/prune-tests/` into `0.22.0` (retiring the otherwise empty `0.24/prune-tests/` epic) so `moq-net`'s ~328K test LOC is pruned now ahead of `0.23` rather than waiting behind `0.23`.

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ **delete `cargo-mutants` entirely**: prune `rs/moq-net`'s `model/` and `lite/` unit tests by direct behavioral/property/model consolidation rather than running a 4-hour/module `cargo-mutants` kill-matrix campaign (rejected: keeping `cargo-mutants` for `model/`, `lite/`, or `ietf/`). Pruning `rs/moq-net/tests/integration/`, `rs/moq-net/src/ietf/`, and redundant cases inside `rs/moq-net-tests/` is tracked independently in [moq-net-integration-and-ietf](https://github.com/moq-dev/moq/pull/14009), and the two hardcoded cap loops in `model/group/test.rs` and `model/track/test.rs` are already parameterized.

[moq-dev/moq#11278](https://github.com/moq-dev/moq/pull/11278) trimmed the integration sweeps' first slice, and [moq-dev/moq#11319](https://github.com/moq-dev/moq/pull/11319) trimmed `model/resume/test.rs` and `kixel-net`'s `route::{relay,node}` unit tests. Apply direct behavioral consolidation to the remaining `model/` and `lite/` test piles, largest first:

- `model/track/test.rs` (32k lines, 931 tests) against track properties, `gaps_model.rs`, `spans_model.rs`, `pool_model.rs`, and `resume_model.rs`.
- `model/origin/tests.rs` (14k lines, 367 tests), `model/resume/test.rs` (11.8k lines, 277 tests), and `model/group/test.rs` (4.2k lines).
- `lite/subscriber/tests.rs` (11.0k lines), `lite/publisher/serve_group_test.rs` (9.0k lines), and `lite/publisher/tests.rs` (3.4k lines) against the `lite` accounting `klaw` models (`lite/accounting_model.rs`, `lite/publisher/accounting_model.rs`) and the `lite`/`session_lite`/`ingest`/`request` fuzz targets.

Guardrails: keep multi-case sweeps, `klaw` models, `resume_model.rs`, fuzz targets, tests asserting a resource bound (record/memory size, charge weight), wakeup/re-park, or wall-clock deadline, and any test named by another file (a skill, quest, or `Mirrors the Rust` comment). Also preserve the 30-day empirically proven `"good tests"` invariants before deleting any unit test covering them: in `model/resume/test.rs`, `a_returning_route_hands_out_a_group_its_capped_copy_retired` (and the capped-copy placement/retirement invariant), `the_fronts_subscription_leaves_changed_ranges_past_a_failed_copy`, `a_later_switch_only_narrows_a_replaced_copys_cap`, `the_fronts_subscription_starts_a_time_range_where_the_serving_copy_resolves_it`, and `a_widened_budget_reads_an_expired_copys_groups_past_a_hand_out` (3-7 bug sessions each on `fedora`); in `lite/publisher/serve_group_test.rs`, `a_join_names_no_gap_past_a_skipped_group`, `lite07_end_*`, `lite07_a_routed_range_past_an_unplaced_start_reports_its_start` (routed-range start reporting past an unplaced/floored start), `a_stale_unacknowledged_fin_is_never_served_again`, `a_missing_head_is_fetched`, and `lite07_meta_serves_*` (30+ bug sessions); and in `model/group/test.rs`, `frames_shed_only_what_a_growing_log_needs`. Delete historical single-bug unit tests whose observable invariant is already proved by a model, property, fuzzer, or consolidated table test, without running `cargo-mutants` or chasing per-helper line coverage.

Decided 2026-12-11 (maintainer, /quest-run): Give each seeded integration sweep (`route_audit::failures::failures_at_one_instant`, `route_failover::live_mesh_link_failure_keeps_presence_p*`, and `catalog_churn`) the `MOQ_ROUTE_SEED` and `MOQ_ROUTE_CASES` settings used by `mesh_withdraw::random_meshes_retract_once`. Lower the default case count on PRs and add the sweeps to `test/route-sweep.sh` so Nightly runs fresh seeds. Preserve any bug found by a seed as a named regression test using the minimized operations. Rejected ranking seeds by mutation because mutant kills miss ordering and interleaving bugs.

Report before/after test compile time, test CPU, test count, test lines, and production line coverage in `## Validation`, using `cargo llvm-cov nextest` with the timed runs' features (`_fuzz` enables `async` in `moq-net`), and confirm every remaining test uses mocked time where applicable (`AGENTS.md` / `quest context`).

Progress in this PR: converted `route_audit::failures::failures_at_one_instant` and `catalog_churn` to `MOQ_ROUTE_SEED` and `MOQ_ROUTE_CASES`, and added them to `test/route-sweep.sh` at 1/20 scale under the `sweep` profile. The remaining `model/` and `lite/` slices proceed directly by behavioral/model consolidation above without `cargo-mutants`.

Public API: none. Wire: none.

## Required

- [Split top Rust merge-conflict test and fuzz files (moq-net track, moq-ffi, moq-mux TS export, moq-net fuzz)](/quest/0.22.0/dev-velocity/split-rust-hot-test-monoliths.md) - splits `rs/moq-net/src/model/track/test.rs` into topic submodules first so concurrent `0.22.0` PRs do not collide on the 1.2 MB monolith

## Related

- [Consolidate moq-net integration, ietf, and moq-net-tests](https://github.com/moq-dev/moq/pull/14009) - owns `tests/integration/`, `src/ietf/`, and `rs/moq-net-tests/`
