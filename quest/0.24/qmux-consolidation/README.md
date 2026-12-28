# Consolidate QMux and kuic state machines and verify them

## Goal

Eliminate the remaining duplicated connection and async handle state machines between `rs/qmux`, `rs/kuic`, `rs/moq-tokio`, and `rs/moq-uring`, and prove the unified state machines with pure `klaw` checks and deterministic Rust-to-JS wire conformance vectors.

Boundaries and non-goals: no wire breaks, no breaking public API changes, and no WASM compilation of `js/qmux`.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the QMux audit):

- Goal: ✅ Confirm full scope including consolidation and formal verification (rejected: Correctness and web-transport ports only; Drop).
- Async handle scope: ✅ Unify sans-IO core AND shared async Session/Stream handles now (rejected: Unify sans-IO core + verification now; defer async handles to `quic-sansio-driver`). `quic-sansio-driver` is deferred, and unifying the handle layer now lets one implementation and one `kio::model` check cover both QUIC and QMux.

Superseded 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants): ✅ use pure `kio::model` state machines instead of new TLA+ models for `verify.md`, retiring Rust TLA+ models across `rs/` (rejected: adding new standalone TLA+ specs).

Superseded 2026-12-24 (maintainer, `/quest-plan` clean-room architecture) and updated 2026-12-28 (maintainer, `/quest-plan` bench gaps to `0.23.x`): ✅ deleted `handles.md`; the shared session/stream/WebTransport/driver consolidation lives in [the unified sans-IO kuic transport spike](/quest/0.23.x/quic-sansio-driver.md), and `core.md` moved to [qmux-kuic-core](/quest/0.23.x/qmux-kuic-core.md), leaving `verify.md` in this epic.

## Related

- [Spike: unified sans-IO QUIC, HTTP/3 WebTransport, and QMux engine in kuic](/quest/0.23.x/quic-sansio-driver.md) - supersedes former `handles.md` and builds directly on `qmux-kuic-core.md`
