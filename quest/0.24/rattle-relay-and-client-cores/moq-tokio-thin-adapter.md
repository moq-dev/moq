# [M] Shrink rs/moq-tokio to a thin optional crates.io Rust-Tokio adapter

## Goal

After `moq-dev/moq#15199` extracts `kuic-tokio`, `web-transport-kuic`, and `kuic-crypto` into `moq-dev/kuic`, [reconnect-and-dialer.md](/quest/0.24/rattle-relay-and-client-cores/reconnect-and-dialer.md) graduates reconnect/failover/dialer state machines to Rattle, and [ws-sansio-framer.md](/quest/0.24/stream-transports/ws-sansio-framer.md) moves RFC 6455 WebSocket framing to Rattle, shrink `rs/moq-tokio` (~60.8k LOC today) strictly to a razor-thin optional `crates.io` Rust-Tokio adapter crate (~2–4k LOC) wrapping `kuic-tokio` + `mir2rs`-emitted Rattle cores for external Rust Tokio consumers, with zero protocol, failover, reconnect, or framing logic remaining in hand-written Rust.

Non-goals: removing `moq-tokio` from `crates.io` (external Rust Tokio users keep a published `crates.io` adapter); breaking `moq-tokio` public Rust APIs outside a breaking cycle; replacing `moq-relay` / `moq-cli` / `moq-ffi` Tokio usage here (retired in `parked/rattle-native-exit/`).

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ keep `moq-tokio` (like `kuic-tokio` in `moq-dev/kuic`) strictly as a minimal optional `crates.io` Rust-Tokio adapter over `mir2rs`-emitted Rattle cores - never carrying protocol logic and never driving our own native binaries once `parked/rattle-native-exit/` lands (rejected: keeping ~60k LOC of protocol/failover/config logic in `rs/moq-tokio`; dropping `crates.io` Rust support).

### Steps

1. Audit every remaining module in `rs/moq-tokio/src/` after `extract-kuic-repo`, `reconnect-and-dialer.md`, and `ws-sansio-framer.md` land: delete duplicated connection/origin/link/transport/worker wrappers superseded by `kuic-tokio` and `rattle/{moq_host,moq_reconnect,qmux}`.
2. Keep only thin Tokio async I/O glue (TCP/Unix/WS/QUIC socket adapters over `kuic-tokio` + `qmux`, DNS/mDNS lookup glue, `MOQ_CONNECT_*`/`MOQ_LISTEN_*` CLI/TOML wrappers for Rust embedders, and `kio` `sim` glue).
3. Document in `rs/moq-tokio/README.md` that `moq-tokio` is a thin Rust-Tokio adapter over proven Rattle cores, and verify `just rs fast moq-tokio`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: land `quest/0.24/extract-kuic-repo/` (`moq-dev/moq#15199`) extracting `kuic-tokio`, `web-transport-kuic`, and `kuic-crypto` into `moq-dev/kuic` and cutting `moq-dev/moq` over to them. Check that `rs/moq-tokio/src/quic/` no longer owns the extracted `kuic-tokio` driver on `main`.

## Required

- [Graduate moq_reconnect and dialer/failover cores from kixel-ai/snek into native Rattle](/quest/0.24/rattle-relay-and-client-cores/reconnect-and-dialer.md) - removes hand-written Rust reconnect/failover/dialer state machines from `rs/moq-tokio`
- [Replace tungstenite with a native Rattle sans-IO RFC 6455 framer in qmux](/quest/0.24/stream-transports/ws-sansio-framer.md) - removes `tungstenite` and Rust WS framing from `rs/moq-tokio`

## Related

- [Publish pure-Rattle crates.io packages with cross-crate mir2rs linking and retire Cargo monorepo plumbing](/quest/parked/rattle-native-exit/crates-io-linked-mir2rs-publish.md) - final `crates.io` publication architecture
