# [M] Emit server 0.5-RTT HTTP/3 SETTINGS in moq-tokio and kuic

## Goal

`moq-tokio`'s WebTransport server queues its HTTP/3 `SETTINGS` frame through `kuic`'s existing 1-RTT transmit path as soon as server Data keys are installed alongside Server Finished (keeping replayable client 0-RTT early data disabled), so native Rust and browser WebTransport clients receive server `SETTINGS` at t = 1.0 RTT and send HTTP/3 `CONNECT` immediately, saving 1 full startup RTT while remaining RFC 9297-compliant and keeping `CONNECT` / auth admission gated on handshake completion.

Non-goals: enabling replayable client 0-RTT session resumption (rejected 2026-11-26 in `/quest/m4/quic-l4s-accecn.md`), changing public `moq-tokio` APIs, or sending non-compliant optimistic client `CONNECT` before server `SETTINGS`.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ emit server 0.5-RTT HTTP/3 `SETTINGS` in `kuic` and `moq-tokio` (rejected: client optimistic `SETTINGS` + `CONNECT` in one flight, which bends RFC 9297 section 3.1 against non-WebTransport H3 servers; skipping H3 `SETTINGS` optimization).

Current bottleneck:
- `rs/moq-tokio/src/quic/web/session.rs:213-216` awaits `Settings::connect(&conn)` (writing client `SETTINGS` and reading server `SETTINGS`) before calling `Connected::open(&conn, request)`.
- `kuic` already transmits queued 1-RTT frames as soon as server `SpaceId::Data` keys are installed (subject to RFC 9000 anti-amplification limits), but `moq-tokio`'s server accept path (`rs/moq-tokio/src/quic/web/server.rs:24-27` and driver `Incoming` / `Connecting`) waits for `State::Established` (Client Finished at t = 1.5 RTT) before opening the HTTP/3 control stream and writing `SETTINGS`.
- Result: native Rust WebTransport pays 4 RTTs before MoQ streams start (QUIC -> H3 `SETTINGS` -> H3 `CONNECT` -> MoQ) instead of 3 RTTs.

Implementation guidance:
- Expose a 0.5-RTT handoff in `moq-tokio`'s QUIC driver (once `handshake_data` / server `SpaceId::Data` keys are available, before Client Finished) so `moq-tokio`'s WebTransport server opens the HTTP/3 control stream and queues server `SETTINGS` into `kuic`'s existing transmit path before the first server flight flushes, while keeping `CONNECT` / auth admission gated on handshake completion (`Established`).
- Add only the minimal `kuic` state/notification hook needed if `kuic` does not yet surface 0.5-RTT readiness to the driver; verify RFC 9000 anti-amplification bounds are respected.
- Verify with a `kuic` sim test and a `moq-tokio` WebTransport RTT-counting test asserting that `SETTINGS` arrives in the server's first 1-RTT flight (t = 1.0 RTT) and native WebTransport completes in 1 fewer RTT than before.

Public API: none (internal `moq-tokio` / `kuic` handshake behavior). Wire: none (standard RFC 9001 0.5-RTT + RFC 9297).

## Related

- [Answer a lite-07 client's first ANNOUNCE_REQUEST without waiting a round trip for its AUTH_OK](/quest/0.22.0/lite-answer-before-auth-verdict.md) - removes the companion +1 RTT in `moq-lite-07` discovery
- [Add L4S and AccECN support (ECT(1) and per-ACK CE counts) to kuic and kongest](/quest/m4/quic-l4s-accecn.md) - records the 2026-11-26 rejection of client 0-RTT early data
