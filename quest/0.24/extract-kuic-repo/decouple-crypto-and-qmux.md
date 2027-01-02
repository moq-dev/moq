# [M] Decouple moq-crypto and qmux from moq-specific dependencies

## Goal

Remove every `moq-*`, `kixel-net`, and `moq`-local Rattle workspace dependency and MoQ-specific CLI/env-var name from `rs/moq-crypto`, `rattle/qmux`, `rs/qmux`, and `js/qmux` (while keeping `js/clock` as a zero-dependency package moving alongside them) so every crate leaving `moq-dev/moq` compiles cleanly with zero references back into `moq-dev/moq`.

Non-goals: moving files out of `moq-dev/moq` yet; changing `MOQ_CONNECT_TLS_*` / `MOQ_LISTEN_TLS_*` CLI flags or TOML schema exposed by `moq-tokio`; changing QMux wire formats.

## Plan

1. **Make `rs/moq-crypto` 100% MoQ-free (prep for `kuic-crypto`)**:
   - Move `rs/moq-crypto/src/tls/cli.rs` (`MOQ_CONNECT_TLS_*` / `MOQ_LISTEN_TLS_*` `usage-rs` CLI flags and flat TOML structs + their CLI tests) into `rs/moq-tokio/src/tls.rs` (keeping `moq-tokio`'s public CLI/config surface unchanged).
   - Remove `usage-rs`, `serde`, and `serde_with` from `rs/moq-crypto/Cargo.toml` if unused outside `tls/cli.rs`, and scrub remaining MoQ-specific thread names (`moq-tls-watch` -> `tls-watch`) and docstrings from `rs/moq-crypto/src/`.
   - Confirm `rs/moq-crypto` depends on zero `moq-*` or `kixel-net` crates (`kio` only from the workspace).
2. **Make `rattle/qmux` self-contained (`deps = []`)**:
   - `rattle/kio` and `rattle/moq_coding` are shared by 20+ Rattle crates staying in `moq-dev/moq`, and `snek.toml` resolves `deps` against local sibling directories. Inline the small QUIC varint, bounded slice reader, and monotonic `Instant`/`Duration` primitives `rattle/qmux` uses directly into `rattle/qmux` (re-proving its 64-bit MIR specs and running `snek prove --write` + `snek upload`) so `rattle/qmux/snek.toml` has `deps = []` and moves to `moq-dev/kuic` cleanly with no cross-repo Rattle cycle (or switch to external `snek` deps if `kixel-ai/snek` adds cross-repo package resolution before `0.24`).
3. **Decouple `rs/qmux` from `kixel-net` and verify `js/qmux` + `js/clock`**:
   - Replace `rs/qmux`'s direct `kixel_net::transport::poll::*`, `kixel_net::bandwidth::{Cap, Limit}`, `kixel_net::Rate`, and `kixel_net::transport::{Address, CloseKind, Liveness, Metrics, Wire, WireSource}` types with `qmux`'s own concrete session/stream/rate/stats/liveness API plus `web-transport-trait` implementations (both async and `poll` traits).
   - Move the `kixel_net::transport::poll::*` and `kixel_net::bandwidth` adapter wrapping `qmux::Session` into `rs/moq-tokio` (or a small adapter module in `rs/moq-net` / `rs/moq-tokio`) so `moq-net`, `moq-relay`, and `moq-tokio` keep their existing QMux transport behavior unchanged.
   - Verify `cargo tree -p qmux --all-features` has zero `kixel-net` or `moq-*` dependencies (`kio`, `moq-crypto`, `rattle/qmux`, and `web-transport-trait` only).
   - Verify `js/clock` (`@moq/clock`, moving alongside `js/qmux` so `@moq/qmux`'s public `Duration` API stays unbroken) has zero workspace dependencies, and `js/qmux` depends only on `@moq/clock` (and decouple `js/qmux/src/registry.test.ts` from `../../../vectors/protocol/qmux.json` or mark that vector file to move with `js/qmux`).
4. **Verify**: run `just rattle`, `just rattle-rust`, `just rs fast moq-crypto`, `just rs fast qmux`, `just rs fast moq-tokio`, `just js test`, `just test interop --all`, and `just ci`.

Public API: breaking in `0.24` (`moq-crypto::tls::cli` moves to `moq-tokio`, `qmux` drops `kixel-net` types in favor of its concrete API + `web-transport-trait`). Wire: none.

## Required

- [Delete deprecated kuic::connection::mux module after rattle/qmux cutover](/quest/0.24/kuic-delete-deprecated-mux.md) - ensures `rs/qmux` is already cut over to `rattle/qmux` and `kuic::connection::mux` is deleted before decoupling

## Related

- [Consolidate QMux onto a single-source Rattle core](/quest/0.23.x/rattle-qmux/README.md) - upstream `rattle/qmux` cutover
- [moq-dev/web-transport#752](https://github.com/moq-dev/web-transport/issues/752) - cross-repo import tracking
