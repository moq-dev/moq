# [L] Consolidate rs/moq-relay cluster, auth, config, and web test bloat

## Goal

Cut ~25k LoC (~60% of `rs/moq-relay`'s 41.4k test LoC vs 23.0k prod LoC, a 1.89× ratio) by replacing white-box cluster/dial, triply-duplicated auth, and field-by-field config/HTTP tests with compact property and table-driven behavioral suites.

Non-goals: weakening `rs/moq-relay/tests/drills.rs`, any `klaw` model (`rs/moq-relay/src/shutdown/model.rs`, `rs/moq-relay/src/cluster/model.rs` + `handoff.rs` declared at `cluster.rs:4285`, `rs/moq-relay/src/auth/refresh/model.rs` declared at `refresh.rs:797` and every helper it imports from `refresh.rs`), Verus proofs (`rs/moq-relay/verify/`), or relay runtime behavior.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ directly consolidate `rs/moq-relay`'s test suite without `cargo-mutants`.

Approach:

1. **Cluster & `DialMap` consolidation** (`rs/moq-relay/src/cluster.rs:4293-7181` `mod tests`, 2,889L/99 tests; `src/cluster/links_test.rs`, 1,664L/27 tests):
   - Preserve `#[cfg(test)] mod model;` at `cluster.rs:4285` (`src/cluster/model.rs` and `src/cluster/model/handoff.rs`) and any test helpers it uses.
   - Replace repetitive `DialMap<T>` placeholder-task and peer-list reconciliation unit tests with **1 randomized `DialMap` state-machine property test** driving add/update/remove across `Static`, `Api`, `Handle`, and `Mdns` sources and verifying active-source precedence, self-dial refusal, rights-change replacement, and cancellation on drop.
2. **Auth triple-duplication cut** (`tests/integration/auth_lifetime.rs` 2,605L/33 tests, `src/auth/refresh.rs:805-2296` 1,492L/40 tests including a real 1s sleep at `:2057`, `src/auth.rs:1477-2299` `mod tests` 823L/37 tests keeping `mod admission_tests;` at `:2301`; ~4.9k LoC duplicating `moq-auth` 6.6k and `moq-net` auth 6.3k):
   - Preserve `#[cfg(test)] mod model;` at `refresh.rs:797` (`src/auth/refresh/model.rs`) and keep or move every helper function in `refresh.rs`'s `mod tests` that `auth/refresh/model.rs` imports.
   - Delete token-parsing, key-format, and prefix-math re-tests already proved in `moq-auth` and `moq-net`.
   - Keep **1 end-to-end relay auth lifecycle behavioral test** (mint -> connect -> refresh -> revoke -> expire -> disconnect, on mocked time) plus distinct relay-specific policy rules.
3. **Config & HTTP endpoint tables** (`src/config.rs:807-2553` `mod tests` 1,747L/49 tests, `src/web.rs:1332-3734` 2,403L/37 tests, `src/internal.rs` 1,161L/21 tests):
   - Collapse individual TOML field tests into **1 declarative valid/invalid TOML config table test** (retaining hidden deprecated-config refusal checks per [remove-deprecated-apis](/quest/0.23/remove-deprecated-apis.md)), and collapse repetitive HTTP handler/metrics formatting tests into **1 HTTP route/status behavioral table test**.
   - **30-day empirical `"good tests"` guardrail (KEEP)**: preserve `web::tests::http_fetch_waits_for_sync_before_ranking_announced_routes` (`rs/moq-relay/src/web.rs:1773`, wait-for-sync HTTP fetch check that caught a real regression in `merge_group` Queue CI).
4. **Validation**: run `just ci` and report before/after test LoC, test count, `moq-relay` test runtime, and coverage in `## Validation`.

Public API: none. Wire: none.
