# [M] Emit server 0.5-RTT HTTP/3 SETTINGS in kuic and moq-tokio

## Goal

A `kuic` server can send 0.5-RTT 1-RTT-protected stream data alongside Server Finished (keeping replayable client 0-RTT early data disabled), and `moq-tokio`'s WebTransport server writes its HTTP/3 `SETTINGS` frame in that 0.5-RTT flight so native Rust and browser WebTransport clients receive server `SETTINGS` at t = 1.0 RTT and send HTTP/3 `CONNECT` immediately, saving 1 full startup RTT while remaining RFC 9297-compliant.

Non-goals: enabling replayable client 0-RTT session resumption (rejected 2026-11-26 in `/quest/m4/quic-l4s-accecn.md`), changing public `moq-tokio` APIs, or sending non-compliant optimistic client `CONNECT` before server `SETTINGS`.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ emit server 0.5-RTT HTTP/3 `SETTINGS` in `kuic` and `moq-tokio` (rejected: client optimistic `SETTINGS` + `CONNECT` in one flight, which bends RFC 9297 section 3.1 against non-WebTransport H3 servers; skipping H3 `SETTINGS` optimization).

Current bottleneck:
- `rs/moq-tokio/src/quic/web/session.rs:213-216` awaits `Settings::connect(&conn)` (writing client `SETTINGS` and reading server `SETTINGS`) before calling `Connected::open(&conn, request)`.
- `rs/moq-tokio/src/quic/web/server.rs:24-27` only accepts the connection and writes server `SETTINGS` once `kuic` enters `State::Established` after Client Finished arrives at t = 1.5 RTT (`rs/kuic/src/connection/mod.rs:3493-3526`).
- Result: native Rust WebTransport pays 4 RTTs before MoQ streams start (QUIC -> H3 `SETTINGS` -> H3 `CONNECT` -> MoQ) instead of 3 RTTs.

Implementation guidance:
- Add server 0.5-RTT transmit support to `kuic` (RFC 9001 section 4.6.2): once server 1-RTT write keys are installed alongside Server Finished, allow the server endpoint to open the HTTP/3 control stream and transmit `SETTINGS` before Client Finished arrives, subject to RFC 9000 anti-amplification limits.
- Wire `moq-tokio`'s WebTransport server accept path to write `SETTINGS` at 0.5 RTT, waiting for Client Finished / `Established` only when handshake confirmation is required (e.g. completing `CONNECT` / auth admission).
- Verify with a `kuic` sim test and a `moq-tokio` WebTransport RTT-counting test asserting that `SETTINGS` arrives in the server's first 1-RTT flight (t = 1.0 RTT) and native WebTransport completes in 1 fewer RTT than before.

Public API: none (internal `kuic` / `moq-tokio` handshake behavior; any new `kuic` helper stays additive or crate-internal). Wire: none (standard RFC 9001 0.5-RTT + RFC 9297).

## Related

- [Eliminate extra startup RTTs and control-stream priority tie in moq-net](/quest/m3/net-startup-rtt-fixes.md) - removes the companion +1 RTT in Rust `moq-lite-07` discovery
- [Add L4S and AccECN support (ECT(1) and per-ACK CE counts) to kuic and kongest](/quest/m4/quic-l4s-accecn.md) - records the 2026-11-26 rejection of client 0-RTT early data
