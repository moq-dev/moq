# [S] Distinguish credit-only transport::Wire from byte-counting instances for non-Linux qmux

## Goal

Non-Linux `qmux` sessions report credit stall/held counters via `moq_net::transport::Wire` without falsely reporting zero `wire_tx`/`wire_rx` bytes or poisoning `moq-net` wire-overhead metrics, and macOS `qmux` optionally reads `tcp_connection_info` wire byte counters.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10947](https://github.com/moq-dev/moq/issues/10947)):
- ✅ Plan in `0.22.x-later` with an additive `moq-net` `transport::Wire` capability rather than breaking `Wire::sent_bytes() -> u64` in `0.23.0` (rejected: closing as Linux-only production; deferring for breaking `Option<u64>` in `0.23.0`).

Implementation guidance:
- Currently `rs/qmux/src/session.rs:29,221,435-437` always returns `Some(Wire)` because `rs/qmux/src/driver.rs:352-356` publishes `credit_stalls`/`credit_held` on all platforms, while `rs/qmux/src/socket.rs:422-439` returns `None` for wire bytes on non-Linux. Meanwhile `rs/moq-net/src/stats.rs:1839-1846` unconditionally sets `inner.traffic.wired = true` whenever `Session::wire()` is called, leaving `wire_tx == 0` while `transmitted_bytes` grows (producing negative wire-overhead deltas).
- Note that while `qmux` is in `version.json` `exemptions.rust`, `moq-net` is **not** exempt, so keep all `moq-net` changes strictly additive:
  - Add a constructor/capability on `moq_net::transport::Wire` (for example `Wire::without_bytes()` and `Wire::counts_bytes(&self) -> bool`, or optional `Wire::bytes()` returning `Option<(u64, u64)>` alongside existing `sent_bytes()`/`received_bytes()`).
  - Have `rs/moq-net/src/stats.rs` set `inner.traffic.wired = counters.counts_bytes()` so credit counters still publish while wire-overhead metrics stay unknown when the transport does not count wire bytes.
  - Have `rs/qmux/src/session.rs` construct `Wire::without_bytes()` when `TcpStats::bytes()` is unavailable on the host OS.
  - Optionally implement macOS `tcp_connection_info` (`tcpi_txbytes`/`tcpi_rxbytes`) in `rs/qmux/src/socket.rs` so macOS hosts report real wire bytes (while Windows and any fallback still exercise `without_bytes()`).
- Add unit tests in `rs/moq-net` verifying credit counters report while `wired` remains false (and wire overhead is not reported as negative) for `Wire::without_bytes()`, plus `rs/qmux` tests.

Public API: additive (`moq_net::transport::Wire` capability method/constructor). Wire: none.

## Closes

- [#10947](https://github.com/moq-dev/moq/issues/10947)
