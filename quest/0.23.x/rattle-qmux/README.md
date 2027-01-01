# Consolidate QMux onto a single-source Rattle core

## Goal

Replace both the hand-written ~3,500-LOC TypeScript QMux protocol mirror (`js/qmux/src/*`) and the hand-written Rust QMux engine (`rs/kuic/src/connection/mux/*`) with one single-source `#![never_panics] #![total]` proven Rattle QMux sans-IO core (`rattle/qmux`) compiled to Rust (`mir2rs`) and `wasm32`/JS (`snek`), eliminating Rust/JS QMux wire and state-machine drift.

Non-goals: breaking frozen `qmux-00`/`01`/`02` wire compatibility (including legacy `qmux-00..02` zero-`final_size` `RESET_STREAM` tolerance); duplicating `kuic`'s QUIC-specific recovery/congestion control inside `rattle/qmux`; changing public `@moq/qmux` or `rs/qmux` APIs outside a `phase = "breaking"` cycle.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit & PR review): ✅ supersede the 2026-11-26 "no WASM compilation of `js/qmux`" boundary in retired `qmux-consolidation` (predating `snek`'s `wasm32` target) and plan a truly single-source `rattle/qmux` consolidation across independently landable `[M]` quests, aligned with `VISION.md` ("One proven Rattle stack, zero hand-maintained mirrors") and building on `snek` `wasm32` output from [bump-snek-v0-3-0.md](/quest/0.23/bump-snek-v0-3-0.md) (rejected: keeping hand-written `js/qmux` alongside `kuic::connection::mux`; porting only `js/qmux` to Rattle while leaving `kuic::connection::mux` as a second Rust implementation).

Updated 2027-01-01 (maintainer, `/quest-plan` vision backlog audit): ✅ promote `rattle-qmux/` from `0.24` to `0.23.x` (keeping `0.23.x` strictly additive by deprecating `kuic::connection::mux` in `rs-cutover.md` and deleting it in `0.24`'s [kuic-delete-deprecated-mux.md](/quest/0.24/kuic-delete-deprecated-mux.md)), drop superseded `qmux-kuic-core.md`, and fold `qmux-consolidation/verify.md` into [verify.md](/quest/0.23.x/rattle-qmux/verify.md) so `rs/kuic/src/connection/mux/*` is retired directly rather than refactored first.

Split into:
1. [core.md](/quest/0.23.x/rattle-qmux/core.md) (`[M]`): Write and prove `rattle/qmux` sans-IO core (wire framing, transport parameters, flow control, stream limits, `RESET_STREAM_AT`, `QX_PING`, datagrams) in 64-bit Rattle MIR with differential parity tests against `kuic::connection::mux`.
2. [rs-cutover.md](/quest/0.23.x/rattle-qmux/rs-cutover.md) (`[M]`): Cut `rs/qmux` over to `rattle/qmux` (`mir2rs`) and mark the superseded `rs/kuic/src/connection/mux/*` module `#[deprecated]` for deletion in `0.24`.
3. [js-cutover.md](/quest/0.23.x/rattle-qmux/js-cutover.md) (`[M]`): Cut `js/qmux` (`@moq/qmux`) over to `rattle/qmux` (`wasm32`) and delete the hand-written TS protocol mirror.
4. [verify.md](/quest/0.23.x/rattle-qmux/verify.md) (`[M]`): Prove `rs/qmux` async driver flush/wakeup ordering with `klaw` and verify Rust/JS conformance vectors across both cut-over implementations.

## Related

- [Spike: unified sans-IO QUIC and HTTP/3 WebTransport engine in kuic](/quest/0.23.x/quic-sansio-driver.md) - QUIC/WebTransport side of transport consolidation
- [Bump snek toolchain pin to snek-v0.3.0 and refresh mir/ records](/quest/0.23/bump-snek-v0-3-0.md) - delivers `mir2llvm` `wasm32` codegen
- [Cut @moq/net (js/net) over to Rattle wasm32 or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - establishes the Rattle `wasm32` npm packaging pattern
