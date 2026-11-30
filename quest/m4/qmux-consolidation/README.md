# Consolidate QMux and kuic state machines and verify them

## Goal

Eliminate the remaining duplicated connection and async handle state machines between `rs/qmux`, `rs/kuic`, `rs/moq-tokio`, and `rs/moq-uring`, and prove the unified state machines with pure `kio::model` checks and deterministic Rust-to-JS wire conformance vectors.

Boundaries and non-goals: no wire breaks, no breaking public API changes, and no WASM compilation of `js/qmux`.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the QMux audit):

- Goal: ✅ Confirm full scope including consolidation and formal verification (rejected: Correctness and web-transport ports only; Drop).
- Async handle scope: ✅ Unify sans-IO core AND shared async Session/Stream handles now (rejected: Unify sans-IO core + verification now; defer async handles to `quic-sansio-driver`). `quic-sansio-driver` is deferred, and unifying the handle layer now lets one implementation and one `kio::model` check cover both QUIC and QMux.

Superseded 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants): ✅ use pure `kio::model` state machines instead of new TLA+ models for `verify.md`, retiring Rust TLA+ models across `rs/` (rejected: adding new standalone TLA+ specs).

Joins `m4` (behind the release cut) because consolidation and formal proofs are internal architecture and verification work with no blocking release consumer. Split into three independently completable quests: sans-IO core unification (`core.md`), shared async handles (`handles.md`), and `kio::model` plus Rust-to-JS conformance verification (`verify.md`).

The [kuic-repo](/quest/m3/kuic-repo/README.md) split moves qmux and kuic to
moq-dev/kuic after the cut while `js/qmux`, moq-tokio, and moq-uring stay.
Before starting `handles` or `verify` after that move, re-plan them for it:
a handle layer shared across repositories becomes public kuic API, and the
conformance vectors live in one repository that the other's tests fetch.

## Related

- [A runtime-free QUIC driver](/quest/m4/quic-sansio-driver.md) - builds on the shared handle layer later
- [Fuzz and benchmark coverage for kuic](/quest/m4/quic-fuzz-and-bench-coverage.md) - complementary `kuic` mux fuzz target
