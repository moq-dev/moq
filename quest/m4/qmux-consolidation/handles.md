# [M] Share one async Session and Stream handle layer across qmux and moq-tokio (and pure helpers with moq-uring)

## Goal

`rs/qmux` and `rs/moq-tokio` share one `Send + Sync` async handle and lifecycle abstraction (`Session`, `SendStream`, `RecvStream`, `RecvLease`, `SendGroup`, and close latch) over `kuic::connection::Connection` and `kuic::connection::mux::Connection`, while keeping `rs/moq-uring`'s strictly single-threaded `!Send` `Rc` + split-`RefCell` driver free of added atomics or mutex overhead (sharing pure stateless helpers only, unless a zero-cost lock-guard abstraction proves zero added instructions/atomics on `moq-uring`).

Boundaries and non-goals: covers the handle/session lifecycle layer, not the UDP/TCP/`io_uring` I/O loops or endpoint tables (which stay in each transport crate / [quic-sansio-driver](/quest/m4/quic-sansio-driver.md)); no breaking public API or wire changes.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the QMux audit): ✅ unify sans-IO core and shared async `Session`/`Stream` handles (rejected: deferring async handles to `quic-sansio-driver`).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ explicitly address the `Send` `Arc<Mutex>` (`qmux`/`moq-tokio`) vs `!Send` `Rc` + split-`RefCell` (`moq-uring`) mismatch (`rs/moq-uring/src/quic/driver/connection.rs:18-53` splits `conn` and `state` into two `RefCell`s with `Cell<usize>` handles, wrapped in `SendWrapper` only at `transport/local.rs`, and `moq-tokio` uses `OnceLock` for outliving `closed` futures): unify the `Send` handle layer across `qmux` and `moq-tokio` (sharing pure state/error helpers with `moq-uring`), or only share the handle shell with `moq-uring` if a zero-cost abstraction adds zero atomics or instructions on `moq-uring`.

Guidance:
- Extract the common `Send` locked-state handle layer (stream send/recv/lease polling, `SendGroup`, terminal error publication, and `poll_closed` latch) behind a narrow internal trait implemented by `kuic::connection::Connection` and `kuic::connection::mux::Connection`.
- Replace duplicated `Send` handle code in `rs/qmux/src/session.rs` and `rs/moq-tokio/src/quic/driver/{connection,send,recv}.rs` with wrappers over that shared layer, keeping transport-specific extras (TLS metadata, `SocketStats`, UDP path metrics) thin.
- Keep `rs/moq-uring`'s `!Send` `Rc` + split-`RefCell` discipline intact (sharing pure helpers only, or proving zero added atomics/instructions via `just bench-profile instructions` if unified).
- Verify no regression in lock contention or wakeups across `qmux`, `moq-tokio`, and `moq-uring` test suites.

Public API: none. Wire: none.

## Required

- [Unify QMux and kuic sans-IO connection state machines](/quest/m4/qmux-consolidation/core.md) - establishes the unified connection-level contract the shared handles wrap

## Related

- [A runtime-free QUIC driver](/quest/m4/quic-sansio-driver.md) - will build on the shared handle layer
