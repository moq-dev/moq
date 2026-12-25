# [L] Consolidate moq-net integration, ietf, and moq-net-tests without cargo-mutants

## Goal

Cut ~70k LoC and ~100+ PR test slot-seconds across `rs/moq-net/tests/integration/` (55.8k LoC, 147 files, 91 version loops, 168 slot-s), `rs/moq-net/src/ietf/` (37.5k LoC, 163 version loops), and redundant scenario cases inside `rs/moq-net-tests/` (2.7k LoC) by replacing white-box `ScriptedSession` tests and 6-version scenario loops with behavioral state-machine and differential wire-codec tests.

Non-goals: touching `rs/moq-net/src/model/` or `rs/moq-net/src/lite/` unit tests (owned by [prune-tests/moq-net.md](/quest/0.24/prune-tests/moq-net.md)), deleting the `rs/moq-net-tests` workspace crate (which exists to keep `_fuzz`/`hang`/`moq-json`/`moq-mux` and `announce_allocs`'s `#[global_allocator]` out of `moq-net`'s integration binary per `rs/moq-net/tests/integration/main.rs:1-8`), weakening `klaw` models or fuzz targets (`ietf`, `session_ietf`, `lite`, `session_lite`), or running `cargo-mutants`.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ delete `cargo-mutants` entirely and directly consolidate `rs/moq-net/tests/integration/`, `rs/moq-net/src/ietf/`, and `rs/moq-net-tests/` onto behavioral/property suites (rejected: keeping a `cargo-mutants` kill-matrix gate for `ietf/`).

Approach:

1. **`rs/moq-net/src/ietf/`** (~37.5k → ~6k LoC, matching `AGENTS.md`: IETF is a low-effort compatibility layer):
   - Replace the 163 per-draft version loops and raw-byte `ScriptedSession` white-box tests (`publisher/serve_tests.rs` 10.0k LoC, `subscriber/tests.rs` 6.2k, `subscriber/stitch_tests.rs` 3.7k, `publisher/tests.rs` 2.8k, `subscriber/joining_fetch_tests.rs` 2.0k, `session/tests.rs` 1.9k, plus 48 smaller files) with:
     - **1 differential wire-codec round-trip property test** across `Draft18`/`Draft20`/`Draft22` verifying encode/decode/framing diffs.
     - **1 latest-draft end-to-end session behavioral matrix** (publish/subscribe/fetch/goaway/error/cancel), relying on `fuzz/fuzz_targets/moq-net/{ietf,session_ietf}.rs` and `ietf-conformance` for hostile/interoperability coverage.
2. **`rs/moq-net/tests/integration/` & `rs/moq-net-tests/`** (~58.5k → ~18k LoC, ~100+ slot-s/PR cut):
   - Collapse the 147 micro-scenario files (`auth.rs` 3.1k, `cross_identity.rs` 1.9k, `route_change.rs` 1.4k, `route_failover.rs` 1.4k, `route_cluster.rs` 1.2k, `route_health.rs` 1.2k, `datagram.rs` 1.2k, `subscribe_ranges.rs` 1.1k, etc.) and their 91 version-multiplication loops onto:
     - Existing `klaw` models (`publisher_accounting`, `idle_model`, `gaps_model`, `spans_model`, `stale_model`) and seeded sweeps (`route_audit`, `catalog_churn`, `mesh_withdraw`).
     - **1 seeded multi-session protocol state-machine property test** on `Lite07` driving random announce/subscribe/auth/route-failover/rejoin/goaway operations over the mock transport and asserting end-to-end delivery and bounded resource usage.
     - **1 version-negotiation smoke test** covering legacy lite/IETF handshakes instead of looping every scenario across 6 versions.
   - Keep the `rs/moq-net-tests` crate intact so its `_fuzz`/`hang`/`moq-json`/`moq-mux` dev-dependencies never unify into `moq-net`'s own test build (`rs/moq-net/tests/integration/main.rs:1-8`), and keep its cross-referenced binaries/modules: `tests/announce_allocs.rs` (separate `#[global_allocator]` binary cited by [hot-path-waste](/quest/0.24/perf/hot-path-waste.md)), `tests/integration/ietf_conformance.rs` (cited by `test/ietf-conformance/README.md:27`), and `tests/integration/lost_snapshot.rs` (cited by [json-window-rejoin](/quest/0.23/json-window-rejoin.md)). Prune only redundant scenario permutations inside `rs/moq-net-tests/tests/integration/` (such as `restart.rs` and `refresh.rs`).
   - **Consolidate unversioned contest permutations (`rs/moq-net/tests/integration/route_audit/contest.rs:112-174`)**: unlike `opposite_claims_each_serve_their_nearest` (`:56`, carried `lite07` identities with no withdrawal), `unversioned()` tests unversioned publishers where relays mint one Identity per announcement and restart readers without splicing when the nearest publisher withdraws. Keep **one** `unversioned` case - either `a_moq_transport_and_a_lite06_publisher_each_serve_their_nearest` (8.62 s, covering both published unversioned wire protocols in one run) or `moq_transport_publishers_each_serve_their_nearest` (2.80 s) if lite-06 Identity minting and withdrawal restart are explicitly verified elsewhere - and delete the two redundant same-version/extra combinations (`lite06_publishers_each_serve_their_nearest` 16.32 s and the other unused permutation, -19.1 to -24.9 slot-s), keeping `unversioned()` live and `opposite_claims_each_serve_their_nearest` (`:56`) intact.
   - **30-day empirical `"good tests"` guardrails (KEEP invariants)**: before collapsing `tests/integration/`, preserve the exact observable invariants of tests proven to catch real bugs in 30d Nightly `rs sweep` and agent transcripts: `cross_identity` (4x Nightly sweep runs [50628006375](https://github.com/moq-dev/moq/actions/runs/50628006375), [50625355204](https://github.com/moq-dev/moq/actions/runs/50625355204), [50305161790](https://github.com/moq-dev/moq/actions/runs/50305161790)), `widened_max_age` (6 bug sessions), `drop_record` (5), `fetch_pipeline` (4), `fetch_fanout` (3), `route_audit::domains` & `route_audit::failures`, `mesh_sweep`, `route_failover`, `range_union_fit`, `subscribe_ranges`, `forgotten_skip`, `silent_hangup`, `relay_upstream_close`, `route_change`, `slow_joiner`, `late_lower_group`, and `wide_key` (either keep them as the concise regression core or prove each invariant in the replacement state-machine test before deleting).
3. **Validation**: run `just ci` and report before/after test LoC, test count, `cargo nextest` slot-seconds for `moq-net`, and coverage in `## Validation`.

Public API: none. Wire: none.

## Related

- [Prune the rest of rs/moq-net's tests](/quest/0.24/prune-tests/moq-net.md) - sibling quest owning `src/model/` and `src/lite/`
- [Pre-cutover trim of js/net tests](/quest/0.22.0/test-consolidation/js-net-pre-cutover.md) - JS counterpart
