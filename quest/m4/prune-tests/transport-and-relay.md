# [M] Prune and consolidate transport and relay unit tests

## Goal

Cut ~35% to 50% of the ~110k test lines across `rs/moq-quic` (34.8k), `rs/moq-tokio` (29.3k), `rs/moq-relay` (29.1k), and `rs/moq-congestion` (16.7k) by consolidating duplicated transport/relay setup and scenario permutations into table-driven/property suites and deleting redundant per-bug regression tests already covered by fuzzers, TLA+ models, or broader integration tests.

Non-goals: deleting fuzzers (`moq-quic/src/fuzz`), TLA+ models, or `test/quic-interop` / `test/smoke` coverage; changing transport, congestion, or relay behavior.

## Plan

Baseline (2026-11-28):

- `rs/moq-quic`: 34,773 test lines (55.8% of crate; `src/tests/mod.rs` 8.3k, `streams/state.rs` tests, `connection/mod.rs` tests).
- `rs/moq-tokio`: 29,342 test lines (56.1% of crate; `tests/integration/broadcast.rs` 3.6k, `quic/driver/tests.rs` 2.9k, inline tests in `connection.rs`, `tls.rs`, `server.rs`, `websocket.rs`).
- `rs/moq-relay`: 29,085 test lines (66.1% of crate; `tests/integration/` and inline tests).
- `rs/moq-congestion`: 16,712 test lines (57.6% of crate; `bbr3/mod.rs` alone is 9.1k lines total).

Approach (following the [epic](/quest/m4/prune-tests/README.md) guardrails):

1. Deduplicate boilerplate connection/relay harness setup and collapse repetitive parameter/state permutations into table-driven tests.
2. Delete narrow historical regression tests whose invariant is already covered by `moq-quic` fuzzers, credit/reconnect/failover TLA+ models, or broader integration tests (accepting minor helper-line coverage drops).
3. Report before/after test LOC, crate coverage, and `cargo nextest run` runtime for all four crates in `## Validation`.

Public API: none. Wire: none.
